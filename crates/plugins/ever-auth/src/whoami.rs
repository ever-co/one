//! `GET /v1/ever-auth/whoami`: the framework's `getCurrentUser()` (`CurrentUser`, as `user`) and
//! `whoami` (`AuthedUser`, as `authed`), with the team, role, effective permissions, project and
//! credential beside them. Not audited: a key's `last_used_at` already records use. No email is
//! returned, so none can end up in a dashboard or a log line.

use axum::Json;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use ever_one_http_api::CurrentPrincipal;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use ever_one_auth::api_keys::KeyInfo;
use ever_one_project_registry_api::ProjectRef;

use crate::caller::{self, Caller, Resolved};
use crate::{Deps, Refusal, db, forbidden, limit, pg, unauthenticated};

#[derive(Debug, Deserialize)]
pub(crate) struct WhoamiQuery {
    /// A project slug in the credential's team (keys and sessions; a job answers its own).
    project: Option<String>,
}

/// The framework's `CurrentUser`, verbatim.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct User {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    handle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
}

/// `AuthedUser`, verbatim (`githubLogin` is null when GitHub is not connected).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Authed {
    user_id: String,
    organization_id: String,
    role: String,
    github_login: Option<String>,
}

#[derive(Debug, Serialize)]
struct Team {
    id: String,
    slug: String,
    name: String,
    personal: bool,
}

#[derive(Debug, Serialize)]
struct Project {
    id: String,
    slug: String,
    provider: String,
    owner: String,
    repo: String,
    branch: String,
}

#[derive(Debug, Serialize)]
struct Credential {
    kind: &'static str,
    id: String,
    job_kind: Option<&'static str>,
    scopes: Option<Vec<String>>,
    #[serde(with = "time::serde::rfc3339::option")]
    expires_at: Option<OffsetDateTime>,
}

#[derive(Debug, Serialize)]
struct GitHub {
    connected: bool,
    login: Option<String>,
}

/// The 200 body (`EverAuthWhoami`).
#[derive(Debug, Serialize)]
pub(crate) struct Whoami {
    user: User,
    authed: Authed,
    workspace: Team,
    role: String,
    permissions: Vec<String>,
    project: Option<Project>,
    credential: Credential,
    github: GitHub,
}

/// The job's own project, or the one `?project=` names in the credential's team.
async fn project_of(
    deps: &Deps,
    who: &Resolved,
    named: Option<&str>,
) -> Result<Option<ProjectRef>, Refusal> {
    match &who.caller {
        Caller::Job(job) => Ok(match job.project_id.as_deref() {
            Some(id) => deps
                .projects
                .by_id(id)
                .await
                .ok()
                .filter(|p| p.workspace == who.workspace),
            None => None,
        }),
        _ => match named {
            Some(slug) => {
                if !who.permissions.contains("projects:read") {
                    return Err(forbidden("Naming a project needs `projects:read`."));
                }
                Ok(Some(deps.projects.resolve(who.workspace, slug).await?))
            }
            None => Ok(None),
        },
    }
}

/// What authenticated the call: never a secret.
fn credential_of(who: &Resolved, key: Option<KeyInfo>) -> Credential {
    match &who.caller {
        Caller::Key { key: id, .. } => Credential {
            kind: who.kind(),
            id: id.clone(),
            job_kind: None,
            scopes: Some(key.as_ref().map(|k| k.scopes.clone()).unwrap_or_default()),
            expires_at: key.and_then(|k| k.expires_at),
        },
        Caller::Session { .. } => Credential {
            kind: who.kind(),
            id: who.id(),
            job_kind: None,
            scopes: None,
            expires_at: None,
        },
        Caller::Job(job) => Credential {
            kind: who.kind(),
            id: job.job_ref.clone(),
            job_kind: Some(job.kind),
            scopes: None,
            expires_at: job.expires_at,
        },
    }
}

pub(crate) async fn handle(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    headers: HeaderMap,
    Query(q): Query<WhoamiQuery>,
) -> Result<Json<Whoami>, Refusal> {
    let who = caller::resolve(&deps, &headers, principal).await?;
    limit(
        &deps.pool,
        &format!("ever-auth:whoami:{}", who.bucket()),
        60,
        deps.settings.whoami_per_minute,
    )
    .await?;

    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let team = ever_one_tenancy::workspaces::get_for(&mut conn, who.workspace, who.account)
        .await
        .map_err(db)?
        .ok_or_else(unauthenticated)?;
    let person = ever_one_auth::accounts::get(&mut conn, who.account)
        .await
        .map_err(db)?
        .ok_or_else(unauthenticated)?;
    let key = match &who.caller {
        Caller::Key { key, .. } => ever_one_auth::api_keys::describe(&mut conn, key)
            .await
            .map_err(db)?,
        _ => None,
    };
    // Someone who signs in with GitHub has a login even before connecting GitHub for repos.
    let signed_in_as = ever_one_auth::identities::username_for(&mut conn, who.account, "github")
        .await
        .map_err(db)?;
    drop(conn);

    let project = project_of(&deps, &who, q.project.as_deref()).await?;
    // From storage only: no network call, nothing unsealed.
    let link = match deps.vcs.get(&deps.settings.github_provider) {
        Some(host) => host.user_link(who.account).await.unwrap_or_else(|e| {
            tracing::warn!(error = %e, "ever-auth: the GitHub connection could not be read");
            None
        }),
        None => None,
    };
    // What `github-token` would conclude, without asking GitHub: a token good for
    // `min_token_minutes`, or one a refresh renews; a never-expiring one only if allowed.
    // A key approved from a team's SSO session, or work started from one, never gets the token:
    // it is not connected for them (spec 011 T-b).
    let reachable = match &who.caller {
        Caller::Job(job) => job.git,
        Caller::Key { principal, .. } => !principal.team_sso(),
        Caller::Session { .. } => true,
    };
    let connected = reachable
        && link.as_ref().is_some_and(|l| {
            l.usable(
                OffsetDateTime::now_utc()
                    + time::Duration::minutes(deps.settings.min_token_minutes),
                deps.settings.allow_non_expiring_tokens,
            )
        });
    let connected_login = link.map(|l| l.login).filter(|l| reachable && !l.is_empty());
    let login = connected_login.clone().or(signed_in_as);

    let credential = credential_of(&who, key);
    let account = who.account.to_string();
    Ok(Json(Whoami {
        user: User {
            id: account.clone(),
            handle: login.clone(),
            display_name: Some(person.name).filter(|n| !n.trim().is_empty()),
        },
        authed: Authed {
            user_id: account,
            organization_id: team.id.to_string(),
            role: team.role.clone(),
            github_login: login,
        },
        workspace: Team {
            id: team.id.to_string(),
            slug: team.slug,
            name: team.name,
            personal: team.personal,
        },
        role: team.role,
        permissions: who.permissions.into_iter().collect(),
        project: project.map(|p| Project {
            id: p.id,
            slug: p.slug,
            provider: p.provider,
            owner: p.owner,
            repo: p.repo,
            branch: p.branch,
        }),
        credential,
        github: GitHub {
            connected,
            login: connected_login,
        },
    }))
}
