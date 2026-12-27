//! `vcs-gitlab` — GitLab (gitlab.com or self-managed) as a Git host (spec 005; rules R7, R17, R22,
//! R43, R50–R57).
//!
//! - **As the person:** OAuth (scope `api`: GitLab has no app model with finer grants) with PKCE,
//!   bound to the browser that started it; tokens sealed, refreshed before they expire (~2 h).
//! - **The watch, per team:** when a project is created, imported or re-pointed, the platform adds
//!   a push hook for that team to the GitLab project as the person (`X-Gitlab-Token` secret,
//!   stored as a hash) and reads HEAD and diffs with a token of one of the team's own members —
//!   the person who connected it, or, once they leave the team or disconnect GitLab, another
//!   member who can see the project. Pushes arrive at `POST /v1/hooks/gitlab/<watch>` and become
//!   the same `vcs.push` events GitHub's do, for that team's projects only.
//! - Configured with `GITLAB_CLIENT_ID` / `GITLAB_CLIENT_SECRET` (and `GITLAB_URL` for a
//!   self-managed instance); without them the plugin is dormant.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

mod api;
mod change;
mod events;
mod source;
#[cfg(any(test, feature = "standin"))]
#[allow(
    clippy::result_large_err,
    reason = "a stand-in's refusals are whole responses; it is test support"
)]
pub mod standin;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::header::{LOCATION, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use ever_one_core::{AccountId, OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_crypto::Sealer;
use ever_one_db::{DbError, OutboxWriter, PgPool};
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal, HttpSurface, PublicUrl, SignedIn};
use ever_one_plugin_api::{
    Capability, Migration, MigrationSet, Plugin, PluginContext, PluginId, PluginManifest,
    PluginResult, Registrar, Registration,
};
use ever_one_vcs_api::{
    ChangedFiles, FileAt, HostAccount, Owner, PUSH_EVENT, RepoRef, RepoSummary, SourceHooks,
    VcsProvider, VcsProviders,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;
use sqlx::postgres::PgRow;
use time::{Duration, OffsetDateTime};

use crate::api::Api;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("vcs-gitlab"),
    name: "GitLab",
    version: "0.1.0",
    description: "GitLab (gitlab.com or self-managed) as a Git host: OAuth, push hooks, the watch.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::PluginRoute,
        Capability::HttpOutbound,
        Capability::SecretsRead,
    ],
    permissions: &[],
    outbound_hosts: &["gitlab.com"],
    env: &["GITLAB_CLIENT_ID", "GITLAB_CLIENT_SECRET", "GITLAB_URL"],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_024_600_000,
        name: "gitlab",
        sql: include_str!("../migrations/20261024600000_gitlab.sql"),
    },
    Migration {
        version: 20_261_025_200_000,
        name: "team_watches",
        sql: include_str!("../migrations/20261025200000_team_watches.sql"),
    },
];

/// A team's watch of one GitLab project.
struct TeamWatch {
    id: String,
    workspace: WorkspaceId,
    project_id: i64,
    account: AccountId,
}

fn team_watch(row: &PgRow) -> Result<TeamWatch, OneError> {
    let parse = |what: &str, e: &dyn std::fmt::Display| {
        OneError::internal(format!("p_vcs_gitlab.watches.{what}: {e}"))
    };
    let workspace: String = row.try_get("workspace_id").map_err(pg)?;
    let account: String = row.try_get("account_id").map_err(pg)?;
    Ok(TeamWatch {
        id: row.try_get("id").map_err(pg)?,
        workspace: workspace.parse().map_err(|e| parse("workspace_id", &e))?,
        project_id: row.try_get("project_id").map_err(pg)?,
        account: account.parse().map_err(|e| parse("account_id", &e))?,
    })
}

/// Where the flow cookie is sent back: only to the callback.
const FLOW_PATH: &str = "/v1/vcs-gitlab/callback";

#[derive(Clone)]
struct GitLab(Arc<Inner>);

struct Inner {
    pool: PgPool,
    sealer: Arc<Sealer>,
    api: Api,
    client_id: String,
    client_secret: String,
    public_url: PublicUrl,
    /// The webhooks workspace connections installed (spec 029 / H08): `sources` keeps them.
    hooks: SourceHooks,
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

fn aad(account: AccountId, which: &str) -> String {
    format!("vcs-gitlab:{which}:{account}")
}

fn env(key: &str) -> Option<String> {
    ever_one_plugin_api::env::var(&crate::MANIFEST, key)
        .ok()
        .filter(|v| !v.trim().is_empty())
}

#[derive(Debug, Deserialize)]
struct Grant {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    error: Option<String>,
    error_description: Option<String>,
}

impl GitLab {
    async fn grant(&self, form: &[(&str, &str)]) -> Result<Grant, OneError> {
        let grant: Grant = self
            .0
            .api
            .http
            .post(format!("{}/oauth/token", self.0.api.base))
            .form(form)
            .send()
            .await
            .map_err(|e| OneError::Upstream {
                service: "gitlab".into(),
                message: e.without_url().to_string(),
            })?
            .json()
            .await
            .map_err(|e| OneError::Upstream {
                service: "gitlab".into(),
                message: e.without_url().to_string(),
            })?;
        if let Some(error) = &grant.error {
            return Err(OneError::invalid(format!(
                "GitLab: {error} {}",
                grant.error_description.as_deref().unwrap_or_default()
            )));
        }
        Ok(grant)
    }

    async fn store<'e>(
        &self,
        exec: impl sqlx::PgExecutor<'e>,
        account: AccountId,
        grant: &Grant,
        who: &HostAccount,
    ) -> Result<(), OneError> {
        let access = grant
            .access_token
            .as_deref()
            .ok_or_else(|| OneError::invalid("GitLab returned no access token"))?;
        let seal = |v: &str, which: &str| {
            self.0
                .sealer
                .seal_str(v, &aad(account, which))
                .map_err(OneError::internal)
        };
        let refresh = grant
            .refresh_token
            .as_deref()
            .map(|r| seal(r, "refresh"))
            .transpose()?;
        sqlx::query(
            "INSERT INTO p_vcs_gitlab.connections
                 (account_id, gitlab_user_id, login, avatar_url, access_token, refresh_token, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (account_id) DO UPDATE SET
                 gitlab_user_id = EXCLUDED.gitlab_user_id, login = EXCLUDED.login,
                 avatar_url = EXCLUDED.avatar_url, access_token = EXCLUDED.access_token,
                 refresh_token = COALESCE(EXCLUDED.refresh_token, p_vcs_gitlab.connections.refresh_token),
                 expires_at = EXCLUDED.expires_at, updated_at = now()",
        )
        .bind(account.to_string())
        .bind(&who.id)
        .bind(&who.login)
        .bind(&who.avatar_url)
        .bind(seal(access, "access")?)
        .bind(refresh)
        .bind(
            grant
                .expires_in
                .map(|s| OffsetDateTime::now_utc() + Duration::seconds(s)),
        )
        .execute(exec)
        .await
        .map_err(pg)?;
        Ok(())
    }

    /// The stored `(login, access token)` when it is good for five more minutes.
    fn fresh(&self, account: AccountId, row: &PgRow) -> Result<Option<(String, String)>, OneError> {
        let expires_at: Option<OffsetDateTime> = row.try_get("expires_at").map_err(pg)?;
        if expires_at.is_some_and(|e| e <= OffsetDateTime::now_utc() + Duration::minutes(5)) {
            return Ok(None);
        }
        let login: String = row.try_get("login").map_err(pg)?;
        let sealed: String = row.try_get("access_token").map_err(pg)?;
        let token = self
            .0
            .sealer
            .open_str(&sealed, &aad(account, "access"))
            .map_err(|_| OneError::forbidden("reconnect GitLab (stored token unreadable)"))?;
        Ok(Some((login, token)))
    }

    /// `(login, access token)`, refreshed when it expires within five minutes. The refresh holds
    /// the account's advisory lock, so two requests never spend the same single-use refresh token:
    /// the second waits, then finds the first one's fresh token. Not a row lock: that would give
    /// the transaction an id across both GitLab calls, and durable consumers read no event past an
    /// open transaction that has one.
    async fn connection(&self, account: AccountId) -> Result<Option<(String, String)>, OneError> {
        let row = sqlx::query(
            "SELECT login, access_token, refresh_token, expires_at
               FROM p_vcs_gitlab.connections WHERE account_id = $1",
        )
        .bind(account.to_string())
        .fetch_optional(&self.0.pool)
        .await
        .map_err(pg)?;
        let Some(row) = row else { return Ok(None) };
        if let Some(fresh) = self.fresh(account, &row)? {
            return Ok(Some(fresh));
        }
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("vcs-gitlab:refresh:{account}"))
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
        let row = sqlx::query(
            "SELECT login, access_token, refresh_token, expires_at
               FROM p_vcs_gitlab.connections WHERE account_id = $1",
        )
        .bind(account.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?;
        let Some(row) = row else { return Ok(None) };
        if let Some(fresh) = self.fresh(account, &row)? {
            return Ok(Some(fresh));
        }
        let refresh: Option<String> = row.try_get("refresh_token").map_err(pg)?;
        let Some(refresh) = refresh else {
            return Ok(None);
        };
        let refresh_token = self
            .0
            .sealer
            .open_str(&refresh, &aad(account, "refresh"))
            .map_err(|_| OneError::forbidden("reconnect GitLab (stored token unreadable)"))?;
        let grant = self
            .grant(&[
                ("client_id", self.0.client_id.as_str()),
                ("client_secret", self.0.client_secret.as_str()),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token.as_str()),
                ("redirect_uri", callback_uri(self).as_str()),
            ])
            .await
            // The host refused the stored refresh token (`bad_refresh_token`, `invalid_grant`):
            // this person must reconnect, which is a conclusion, not an outage.
            .map_err(|e| match e {
                OneError::Invalid(why) => OneError::forbidden(format!("reconnect GitLab ({why})")),
                other => other,
            })?;
        let token = grant
            .access_token
            .clone()
            .ok_or_else(|| OneError::forbidden("GitLab refused to refresh; reconnect GitLab"))?;
        let who = self.0.api.whoami(&token).await?;
        // Disconnected (or connected again) while the host answered: the refresh must not bring the
        // old connection back. Locked only now, after the calls, so the transaction has no id
        // while it waits on them.
        let still: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM p_vcs_gitlab.connections
              WHERE account_id = $1 AND refresh_token = $2 FOR UPDATE",
        )
        .bind(account.to_string())
        .bind(&refresh)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?;
        if still.is_none() {
            return Ok(None);
        }
        self.store(&mut *tx, account, &grant, &who).await?;
        tx.commit().await.map_err(pg)?;
        Ok(Some((who.login, token)))
    }

    /// Revokes a token at GitLab (best effort: the connection is forgotten either way).
    async fn revoke(&self, token: &str) {
        let _ = self
            .0
            .api
            .http
            .post(format!("{}/oauth/revoke", self.0.api.base))
            .form(&[
                ("client_id", self.0.client_id.as_str()),
                ("client_secret", self.0.client_secret.as_str()),
                ("token", token),
            ])
            .send()
            .await;
    }

    /// `workspace`'s watch of `repo` (by its current path).
    async fn watch_of(
        &self,
        workspace: WorkspaceId,
        repo: &RepoRef,
    ) -> Result<Option<TeamWatch>, OneError> {
        sqlx::query(
            "SELECT id, workspace_id, project_id, account_id FROM p_vcs_gitlab.watches
              WHERE workspace_id = $1 AND lower(path) = lower($2)",
        )
        .bind(workspace.to_string())
        .bind(repo.full_name())
        .fetch_optional(&self.0.pool)
        .await
        .map_err(pg)?
        .as_ref()
        .map(team_watch)
        .transpose()
    }

    /// The token a team's watch reads with: the member who connected it while they are still a
    /// member with a GitLab connection, else another member whose token can see the project (the
    /// watch moves to them). `None`: nobody in the team can read it now.
    async fn watch_token(&self, w: &TeamWatch) -> Result<Option<String>, OneError> {
        let member: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM one_memberships WHERE workspace_id = $1 AND account_id = $2)",
        )
        .bind(w.workspace.to_string())
        .bind(w.account.to_string())
        .fetch_one(&self.0.pool)
        .await
        .map_err(pg)?;
        if member {
            match self.connection(w.account).await {
                Ok(Some((_, token))) => return Ok(Some(token)),
                Ok(None) => {}
                // Revoked at GitLab or a lapsed refresh token: a teammate takes over.
                Err(e) => {
                    tracing::info!(watch = %w.id, error = %e, "gitlab: the watch's token is dead");
                }
            }
        }
        self.rehome(w, w.account).await
    }

    /// Moves a watch to another member of its team (not `except`) whose GitLab token can see the
    /// project; returns that token.
    async fn rehome(&self, w: &TeamWatch, except: AccountId) -> Result<Option<String>, OneError> {
        let candidates: Vec<String> = sqlx::query_scalar(
            "SELECT c.account_id FROM p_vcs_gitlab.connections c
               JOIN one_memberships m ON m.account_id = c.account_id
              WHERE m.workspace_id = $1 AND c.account_id <> $2
              ORDER BY c.updated_at DESC LIMIT 20",
        )
        .bind(w.workspace.to_string())
        .bind(except.to_string())
        .fetch_all(&self.0.pool)
        .await
        .map_err(pg)?;
        for candidate in candidates {
            let Ok(account) = candidate.parse::<AccountId>() else {
                continue;
            };
            let Ok(Some((_, token))) = self.connection(account).await else {
                continue;
            };
            if matches!(
                self.0.api.project(&token, &w.project_id.to_string()).await,
                Ok(Some(_))
            ) {
                sqlx::query("UPDATE p_vcs_gitlab.watches SET account_id = $2 WHERE id = $1")
                    .bind(&w.id)
                    .bind(&candidate)
                    .execute(&self.0.pool)
                    .await
                    .map_err(pg)?;
                return Ok(Some(token));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
impl GitLab {
    /// The provider against a stand-in API at `base` (tests only): the connection plane reaches
    /// no database, so the pool is never connected.
    pub(crate) fn for_standin(base: &str) -> Self {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://standin@127.0.0.1:9/standin")
            .expect("a lazy pool");
        Self(Arc::new(Inner {
            pool,
            sealer: Arc::new(Sealer::ephemeral().expect("a sealer")),
            api: Api {
                http: reqwest::Client::new(),
                base: base.to_owned(),
            },
            client_id: "client".into(),
            client_secret: "secret".into(),
            public_url: PublicUrl("https://one.example".into()),
            hooks: SourceHooks::new(),
        }))
    }
}

fn callback_uri(gl: &GitLab) -> String {
    gl.0.public_url.join(FLOW_PATH)
}

#[async_trait]
impl VcsProvider for GitLab {
    fn id(&self) -> &'static str {
        "gitlab"
    }

    fn label(&self) -> &'static str {
        "GitLab"
    }

    async fn user_token(&self, account: AccountId) -> Result<Option<String>, OneError> {
        Ok(self.connection(account).await?.map(|(_, t)| t))
    }

    async fn whoami(&self, token: &str) -> Result<HostAccount, OneError> {
        self.0.api.whoami(token).await
    }

    async fn owners(&self, token: &str) -> Result<Vec<Owner>, OneError> {
        self.0.api.owners(token).await
    }

    async fn repos(&self, token: &str, owner: &str) -> Result<Vec<RepoSummary>, OneError> {
        self.0.api.repos(token, owner).await
    }

    async fn repo(&self, token: &str, repo: &RepoRef) -> Result<Option<RepoSummary>, OneError> {
        Ok(self.0.api.repo(token, repo).await?.map(|(s, _)| s))
    }

    async fn branches(&self, token: &str, repo: &RepoRef) -> Result<Vec<String>, OneError> {
        self.0.api.branches(token, repo).await
    }

    async fn create_repo(
        &self,
        token: &str,
        owner: &str,
        name: &str,
        private: bool,
    ) -> Result<RepoSummary, OneError> {
        self.0.api.create_repo(token, owner, name, private).await
    }

    async fn read_file(
        &self,
        token: &str,
        repo: &RepoRef,
        path: &str,
        git_ref: &str,
    ) -> Result<Option<FileAt>, OneError> {
        Ok(self
            .0
            .api
            .file(token, repo, path, git_ref)
            .await?
            .map(|(f, _)| f))
    }

    async fn write_file(
        &self,
        token: &str,
        repo: &RepoRef,
        path: &str,
        content: &str,
        message: &str,
        branch: &str,
        prior_sha: Option<&str>,
    ) -> Result<String, OneError> {
        // GitLab's concurrency token is the last commit, ours the blob: check the blob, then let
        // GitLab refuse if anything landed in between (R43: never an overwrite).
        let current = self.0.api.file(token, repo, path, branch).await?;
        let last_commit = match (prior_sha, &current) {
            (None, None) => None,
            (None, Some(_)) => {
                return Err(OneError::Conflict(format!(
                    "stale: `{path}` already exists — read it first"
                )));
            }
            (Some(_), None) => {
                return Err(OneError::Conflict(format!("stale: `{path}` was removed")));
            }
            (Some(sha), Some((file, commit))) => {
                if file.sha != sha {
                    return Err(OneError::Conflict(format!(
                        "stale: `{path}` changed since it was read"
                    )));
                }
                Some(commit.clone())
            }
        };
        self.0
            .api
            .write(
                token,
                repo,
                path,
                content,
                message,
                branch,
                last_commit.as_deref(),
            )
            .await?;
        self.0
            .api
            .head(token, repo, branch)
            .await?
            .ok_or_else(|| OneError::not_found("the branch is gone"))
    }

    async fn delete_file(
        &self,
        token: &str,
        repo: &RepoRef,
        path: &str,
        message: &str,
        branch: &str,
        sha: &str,
    ) -> Result<(), OneError> {
        let Some((file, commit)) = self.0.api.file(token, repo, path, branch).await? else {
            return Ok(());
        };
        if file.sha != sha {
            return Err(OneError::Conflict(format!(
                "stale: `{path}` changed since it was read"
            )));
        }
        self.0
            .api
            .delete(token, repo, path, message, branch, &commit)
            .await
    }

    async fn readme(&self, token: &str, repo: &RepoRef) -> Result<Option<String>, OneError> {
        let Some((summary, _)) = self.0.api.repo(token, repo).await? else {
            return Ok(None);
        };
        for name in ["README.md", "readme.md", "README", "README.rst"] {
            if let Some((f, _)) = self
                .0
                .api
                .file(token, repo, name, &summary.default_branch)
                .await?
            {
                return Ok(Some(f.content));
            }
        }
        Ok(None)
    }

    async fn watch_head(
        &self,
        workspace: WorkspaceId,
        repo: &RepoRef,
        branch: &str,
    ) -> Result<Option<String>, OneError> {
        let Some(w) = self.watch_of(workspace, repo).await? else {
            return Ok(None);
        };
        let Some(token) = self.watch_token(&w).await? else {
            return Ok(None);
        };
        self.0
            .api
            .head_at(&token, &w.project_id.to_string(), branch)
            .await
    }

    async fn watch_list(
        &self,
        workspace: WorkspaceId,
        repo: &RepoRef,
        dir: &str,
        git_ref: &str,
    ) -> Result<Option<Vec<String>>, OneError> {
        let Some(w) = self.watch_of(workspace, repo).await? else {
            return Ok(None);
        };
        let Some(token) = self.watch_token(&w).await? else {
            return Ok(None);
        };
        self.0
            .api
            .tree_at(&token, &w.project_id.to_string(), dir, git_ref)
            .await
            .map(Some)
    }

    async fn watch_file(
        &self,
        workspace: WorkspaceId,
        repo: &RepoRef,
        path: &str,
        git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        let Some(w) = self.watch_of(workspace, repo).await? else {
            return Ok(None);
        };
        let Some(token) = self.watch_token(&w).await? else {
            return Ok(None);
        };
        self.0
            .api
            .raw_at(&token, &w.project_id.to_string(), path, git_ref)
            .await
    }

    async fn watch_compare(
        &self,
        workspace: WorkspaceId,
        repo: &RepoRef,
        base: &str,
        head: &str,
    ) -> Result<Option<ChangedFiles>, OneError> {
        let Some(w) = self.watch_of(workspace, repo).await? else {
            return Ok(None);
        };
        let Some(token) = self.watch_token(&w).await? else {
            return Ok(None);
        };
        self.0
            .api
            .compare_at(&token, &w.project_id.to_string(), base, head)
            .await
    }

    async fn watch_repo(
        &self,
        workspace: WorkspaceId,
        account: AccountId,
        token: &str,
        repo: &RepoRef,
    ) -> Result<(), OneError> {
        let Some((summary, project_id)) = self.0.api.repo(token, repo).await? else {
            return Err(OneError::not_found("the GitLab project is not visible"));
        };
        let path = format!("{}/{}", summary.owner, summary.name);
        for _ in 0..2 {
            let id = ulid::Ulid::new().to_string().to_lowercase();
            // The team's watch is reserved before its hook exists, so two imports at once add one
            // hook between them.
            let reserved = sqlx::query(
                "INSERT INTO p_vcs_gitlab.watches
                     (id, workspace_id, project_id, path, account_id, hook_id, secret_hash)
                 VALUES ($1, $2, $3, $4, $5, 0, '')
                 ON CONFLICT (workspace_id, project_id) DO NOTHING",
            )
            .bind(&id)
            .bind(workspace.to_string())
            .bind(project_id)
            .bind(&path)
            .bind(account.to_string())
            .execute(&self.0.pool)
            .await
            .map_err(pg)?
            .rows_affected()
                == 1;
            if !reserved {
                // Already watched for this team (another project on the same repo): follow a
                // rename; a reservation abandoned mid-way (no hook after ten minutes) is retried.
                let abandoned = sqlx::query(
                    "UPDATE p_vcs_gitlab.watches SET path = $3
                      WHERE workspace_id = $1 AND project_id = $2
                  RETURNING hook_id = 0 AND created_at < now() - interval '10 minutes' AS abandoned",
                )
                .bind(workspace.to_string())
                .bind(project_id)
                .bind(&path)
                .fetch_optional(&self.0.pool)
                .await
                .map_err(pg)?
                .map(|r| r.try_get::<bool, _>("abandoned"))
                .transpose()
                .map_err(pg)?
                .unwrap_or(false);
                if !abandoned {
                    return Ok(());
                }
                sqlx::query(
                    "DELETE FROM p_vcs_gitlab.watches
                      WHERE workspace_id = $1 AND project_id = $2 AND hook_id = 0",
                )
                .bind(workspace.to_string())
                .bind(project_id)
                .execute(&self.0.pool)
                .await
                .map_err(pg)?;
                continue;
            }
            let secret = ever_one_auth::tokens::generate();
            let url = self.0.public_url.join(&format!("/v1/hooks/gitlab/{id}"));
            return match self.0.api.add_hook(token, project_id, &url, &secret).await {
                Ok(hook) => {
                    sqlx::query(
                        "UPDATE p_vcs_gitlab.watches SET hook_id = $2, secret_hash = $3 WHERE id = $1",
                    )
                    .bind(&id)
                    .bind(hook)
                    .bind(ever_one_auth::tokens::hash(&secret))
                    .execute(&self.0.pool)
                    .await
                    .map_err(pg)?;
                    Ok(())
                }
                Err(e) => {
                    sqlx::query("DELETE FROM p_vcs_gitlab.watches WHERE id = $1")
                        .bind(&id)
                        .execute(&self.0.pool)
                        .await
                        .map_err(pg)?;
                    Err(e)
                }
            };
        }
        Ok(())
    }

    fn parse_url(&self, input: &str) -> Option<RepoRef> {
        parse_project_url(&self.0.api.base, input)
    }

    /// Spec 029 / H08 decision 4: a token is linked when it passes `whoami` and sees a project.
    async fn verify_link(
        &self,
        _account: AccountId,
        cx: &ever_one_vcs_api::SourceCx,
    ) -> Result<ever_one_vcs_api::LinkProof, OneError> {
        use ever_one_vcs_api::{Credential, LinkProof};
        if cx
            .base_url
            .as_deref()
            .is_some_and(|b| b.trim_end_matches('/') != self.0.api.base)
        {
            return Err(OneError::invalid(
                "this GitLab provider serves its configured instance only",
            ));
        }
        match &cx.credential {
            Credential::Token { value, .. } => {
                let me = self.0.api.whoami(value).await?;
                if !self.0.api.sees_a_project(value).await? {
                    return Err(OneError::forbidden("the token sees no project"));
                }
                Ok(LinkProof {
                    label: me.login.clone(),
                    external_ref: None,
                    login: Some(me.login),
                    host_key: None,
                })
            }
            Credential::None => Ok(LinkProof {
                label: "public projects".into(),
                external_ref: None,
                login: None,
                host_key: None,
            }),
            _ => Err(ever_one_vcs_api::unsupported("gitlab", "verify_link")),
        }
    }

    async fn source_repos(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        query: Option<&str>,
        page: u32,
    ) -> Result<Vec<ever_one_vcs_api::SourceRepo>, OneError> {
        self.src_repos(cx, query, page).await
    }

    async fn repo_info(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
    ) -> Result<Option<ever_one_vcs_api::SourceRepo>, OneError> {
        self.src_repo_info(cx, repo).await
    }

    async fn source_branches(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
    ) -> Result<Vec<ever_one_vcs_api::RefInfo>, OneError> {
        self.src_branches(cx, repo).await
    }

    async fn tags(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        page: u32,
    ) -> Result<Vec<ever_one_vcs_api::RefInfo>, OneError> {
        self.src_tags(cx, repo, page).await
    }

    async fn resolve_ref(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        self.src_resolve(cx, repo, git_ref).await
    }

    async fn list_tree(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        git_ref: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<ever_one_vcs_api::TreeEntry>, OneError> {
        self.src_tree(cx, repo, git_ref, path, limit).await
    }

    async fn read_blob(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        git_ref: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, OneError> {
        self.src_blob(cx, repo, git_ref, path, max_bytes).await
    }

    async fn commit(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        sha: &str,
    ) -> Result<Option<ever_one_vcs_api::CommitInfo>, OneError> {
        self.src_commit(cx, repo, sha).await
    }

    /// With the connection's own credential, never a team watch's.
    async fn compare(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        base: &str,
        head: &str,
    ) -> Result<Option<ChangedFiles>, OneError> {
        self.src_compare(cx, repo, base, head).await
    }

    async fn clone_credential(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        ttl: Duration,
    ) -> Result<ever_one_vcs_api::CloneCredential, OneError> {
        self.src_clone(cx, repo, &[], ttl)
    }

    async fn clone_credential_with(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        submodules: &[RepoRef],
        ttl: Duration,
    ) -> Result<ever_one_vcs_api::CloneCredential, OneError> {
        self.src_clone(cx, repo, submodules, ttl)
    }

    async fn provision_clone_token(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        name: &str,
    ) -> Result<Option<ever_one_vcs_api::RepoCredential>, OneError> {
        self.src_provision_token(cx, repo, name).await
    }

    async fn revoke_clone_token(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        external_id: &str,
    ) -> Result<(), OneError> {
        self.src_revoke_token(cx, repo, external_id).await
    }

    async fn pull_request(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Option<ever_one_vcs_api::PullRequestInfo>, OneError> {
        self.src_pull(cx, repo, number).await
    }

    async fn author_permission(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        login: &str,
    ) -> Result<ever_one_vcs_api::RepoPermission, OneError> {
        self.src_permission(cx, repo, login).await
    }

    async fn create_branch(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        name: &str,
        from_sha: &str,
    ) -> Result<(), OneError> {
        self.chg_create_branch(cx, repo, name, from_sha).await
    }

    async fn commit_files(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        branch: &str,
        parent_sha: &str,
        files: &[ever_one_vcs_api::FileChange],
        message: &str,
    ) -> Result<String, OneError> {
        self.chg_commit_files(cx, repo, branch, parent_sha, files, message)
            .await
    }

    async fn open_change_request(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<ever_one_vcs_api::ChangeRequest, OneError> {
        self.chg_open(cx, repo, head, base, title, body).await
    }

    async fn change_request(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Option<ever_one_vcs_api::ChangeRequestState>, OneError> {
        self.chg_state(cx, repo, number).await
    }

    async fn close_change_request(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        number: u64,
        comment: &str,
    ) -> Result<(), OneError> {
        self.chg_close(cx, repo, number, comment).await
    }

    async fn merge_change_request(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<String, OneError> {
        self.chg_merge(cx, repo, number).await
    }

    async fn set_commit_status(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        sha: &str,
        status: &ever_one_vcs_api::CommitStatus,
    ) -> Result<(), OneError> {
        self.chg_set_status(cx, repo, sha, status).await
    }

    async fn upsert_pr_comment(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        number: u64,
        marker: &str,
        body: &str,
        known: Option<&str>,
    ) -> Result<String, OneError> {
        self.chg_upsert_note(cx, repo, number, marker, body, known)
            .await
    }

    async fn install_webhook(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        hook: &ever_one_vcs_api::HookSpec,
    ) -> Result<ever_one_vcs_api::HookRef, OneError> {
        self.src_install_hook(cx, repo, hook).await
    }

    async fn remove_webhook(
        &self,
        cx: &ever_one_vcs_api::SourceCx,
        repo: &RepoRef,
        hook: &ever_one_vcs_api::HookRef,
    ) -> Result<(), OneError> {
        self.src_remove_hook(cx, repo, hook).await
    }
}

// ── the person's connection ─────────────────────────────────────────────────

fn browser_only(signed_in: &SignedIn) -> ApiResult<()> {
    match signed_in.principal {
        Principal::Account { .. } => Ok(()),
        // A person's Git connections stay out of reach of a team's SSO session (spec 011 T-b).
        Principal::WorkspaceSession { .. } => Err(ApiError::forbidden(
            "connect Git from your full sign-in, not a team's single sign-on",
        )),
        _ => Err(ApiError::forbidden(
            "the GitLab connection needs a browser session, not an API key",
        )),
    }
}

fn found(location: &str) -> Response {
    let mut response = StatusCode::FOUND.into_response();
    if let Ok(v) = HeaderValue::from_str(location) {
        response.headers_mut().insert(LOCATION, v);
    }
    response
}

async fn dormant_status() -> Json<Value> {
    Json(json!({ "configured": false, "connected": null }))
}

async fn status(State(gl): State<GitLab>, signed_in: SignedIn) -> ApiResult<Json<Value>> {
    browser_only(&signed_in)?;
    let login = gl
        .connection(signed_in.account)
        .await
        .ok()
        .flatten()
        .map(|(login, _)| login);
    Ok(Json(json!({
        "configured": true,
        "base_url": gl.0.api.base,
        "connected": login.map(|l| json!({ "login": l })),
    })))
}

#[derive(Deserialize)]
struct ConnectQuery {
    redirect: Option<String>,
}

async fn connect(
    State(gl): State<GitLab>,
    signed_in: SignedIn,
    Query(q): Query<ConnectQuery>,
) -> ApiResult<Response> {
    browser_only(&signed_in)?;
    let mut conn =
        gl.0.pool
            .acquire()
            .await
            .map_err(|e| ApiError::from(pg(e)))?;
    let (state, verifier) = ever_one_auth::oauth_state::put(
        &mut conn,
        "vcs-gitlab",
        ever_one_auth::login::safe_redirect(q.redirect.as_deref()).as_deref(),
        Some(signed_in.account),
        OffsetDateTime::now_utc(),
    )
    .await
    .map_err(|e| ApiError::from(OneError::from(e)))?;
    let mut url = url::Url::parse(&format!("{}/oauth/authorize", gl.0.api.base))
        .map_err(|e| ApiError::from(OneError::internal(e)))?;
    url.query_pairs_mut()
        .append_pair("client_id", &gl.0.client_id)
        .append_pair("redirect_uri", &callback_uri(&gl))
        .append_pair("response_type", "code")
        .append_pair("state", &state)
        .append_pair(
            "code_challenge",
            &ever_one_auth::tokens::pkce_challenge(&verifier),
        )
        .append_pair("code_challenge_method", "S256")
        .append_pair("scope", "api");
    let mut response = found(url.as_str());
    if let Ok(v) = HeaderValue::from_str(&ever_one_auth::cookies::flow(
        &state,
        FLOW_PATH,
        gl.0.public_url.0.starts_with("https://"),
    )) {
        response.headers_mut().append(SET_COOKIE, v);
    }
    Ok(response)
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

async fn callback(
    State(gl): State<GitLab>,
    CurrentPrincipal(principal): CurrentPrincipal,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let fallback = "/settings/account?tab=git";
    let result: Result<String, String> = async {
        if let Some(error) = q.error {
            return Err(format!("GitLab declined: {error}"));
        }
        let (Some(code), Some(state)) = (q.code, q.state) else {
            return Err("the GitLab response was incomplete".into());
        };
        let bound = ever_one_auth::cookies::read(&headers, ever_one_auth::cookies::FLOW)
            .is_some_and(|c| ever_one_auth::tokens::constant_time_eq(&c, &state));
        if !bound {
            return Err("start connecting GitLab again from this browser".into());
        }
        let mut conn = gl.0.pool.acquire().await.map_err(|e| e.to_string())?;
        let taken = ever_one_auth::oauth_state::take(&mut conn, &state, OffsetDateTime::now_utc())
            .await
            .map_err(|e| e.to_string())?
            .filter(|t| t.provider == "vcs-gitlab")
            .ok_or("this GitLab connection attempt expired — try again")?;
        drop(conn);
        let account = taken
            .link_account
            .ok_or("sign in before connecting GitLab")?;
        if !matches!(principal, Principal::Account { account: a, .. } if a == account) {
            return Err("sign in to the account you are connecting, then try again".into());
        }
        let grant = gl
            .grant(&[
                ("client_id", gl.0.client_id.as_str()),
                ("client_secret", gl.0.client_secret.as_str()),
                ("code", code.as_str()),
                ("grant_type", "authorization_code"),
                ("redirect_uri", callback_uri(&gl).as_str()),
                ("code_verifier", taken.verifier.as_str()),
            ])
            .await
            .map_err(|e| e.to_string())?;
        let access = grant
            .access_token
            .clone()
            .ok_or("GitLab returned no token")?;
        let who = gl.0.api.whoami(&access).await.map_err(|e| e.to_string())?;
        gl.store(&gl.0.pool, account, &grant, &who)
            .await
            .map_err(|e| e.to_string())?;
        Ok(taken.redirect.unwrap_or_else(|| fallback.to_owned()))
    }
    .await;
    let mut response = match result {
        Ok(to) => found(&to),
        Err(message) => found(&format!(
            "{fallback}&error={}",
            url::form_urlencoded::byte_serialize(message.as_bytes()).collect::<String>()
        )),
    };
    if let Ok(v) = HeaderValue::from_str(&ever_one_auth::cookies::clear_flow(FLOW_PATH)) {
        response.headers_mut().append(SET_COOKIE, v);
    }
    response
}

/// Forgets the person's GitLab connection. Their teams' watches move to a teammate who can read
/// the project; a watch nobody else can read stops, and its hook is removed while the person's
/// token still works. The token is revoked at GitLab.
async fn disconnect(State(gl): State<GitLab>, signed_in: SignedIn) -> ApiResult<StatusCode> {
    browser_only(&signed_in)?;
    let account = signed_in.account;
    let token = gl.connection(account).await.ok().flatten().map(|(_, t)| t);
    let rows = sqlx::query(
        "SELECT id, workspace_id, project_id, account_id, hook_id FROM p_vcs_gitlab.watches
          WHERE account_id = $1 AND workspace_id IS NOT NULL",
    )
    .bind(account.to_string())
    .fetch_all(&gl.0.pool)
    .await
    .map_err(|e| ApiError::from(pg(e)))?;
    for row in &rows {
        let w = team_watch(row)?;
        if gl.rehome(&w, account).await.ok().flatten().is_some() {
            continue;
        }
        let hook_id: i64 = row.try_get("hook_id").map_err(|e| ApiError::from(pg(e)))?;
        if let Some(t) = &token
            && hook_id != 0
            && let Err(e) = gl.0.api.remove_hook(t, w.project_id, hook_id).await
        {
            tracing::warn!(error = %e, "gitlab: the hook could not be removed");
        }
        sqlx::query("DELETE FROM p_vcs_gitlab.watches WHERE id = $1")
            .bind(&w.id)
            .execute(&gl.0.pool)
            .await
            .map_err(|e| ApiError::from(pg(e)))?;
    }
    if let Some(t) = &token {
        gl.revoke(t).await;
    }
    sqlx::query("DELETE FROM p_vcs_gitlab.connections WHERE account_id = $1")
        .bind(account.to_string())
        .execute(&gl.0.pool)
        .await
        .map_err(|e| ApiError::from(pg(e)))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn token_of(gl: &GitLab, account: AccountId) -> ApiResult<String> {
    gl.user_token(account).await?.ok_or_else(|| {
        ApiError::from(OneError::invalid(
            "gitlab-not-connected: connect GitLab first",
        ))
    })
}

async fn owners(State(gl): State<GitLab>, signed_in: SignedIn) -> ApiResult<Json<Vec<Owner>>> {
    browser_only(&signed_in)?;
    let token = token_of(&gl, signed_in.account).await?;
    Ok(Json(gl.0.api.owners(&token).await?))
}

#[derive(Deserialize)]
struct ReposQuery {
    owner: String,
}

async fn repos(
    State(gl): State<GitLab>,
    signed_in: SignedIn,
    Query(q): Query<ReposQuery>,
) -> ApiResult<Json<Vec<RepoSummary>>> {
    browser_only(&signed_in)?;
    let token = token_of(&gl, signed_in.account).await?;
    Ok(Json(gl.0.api.repos(&token, &q.owner).await?))
}

// ── push hooks ──────────────────────────────────────────────────────────────

/// A verified hook delivery → `vcs.push`, `vcs.tag` or `vcs.pull_request` for the hook's team
/// (an unknown hook or a bad secret 401 alike, anything else 200, a failure 500 → retried).
async fn hook(
    State(gl): State<GitLab>,
    Path(watch): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, &'static str) {
    match receive(&gl, &watch, &headers, &body).await {
        Ok(answer) => answer,
        Err(e) => {
            tracing::warn!(error = %e, "gitlab hook failed; GitLab will retry");
            (StatusCode::INTERNAL_SERVER_ERROR, "not processed")
        }
    }
}

/// A project URL of the instance at `base` → its repo address: same scheme, host and port, under
/// the instance's own path; `.git` and a trailing slash are ignored; GitLab's `/-/` pages are not
/// projects.
fn parse_project_url(base: &str, input: &str) -> Option<RepoRef> {
    let base = url::Url::parse(base).ok()?;
    let url = url::Url::parse(input.trim()).ok()?;
    if url.scheme() != base.scheme()
        || url.host_str() != base.host_str()
        || url.port_or_known_default() != base.port_or_known_default()
    {
        return None;
    }
    let prefix = base.path().trim_end_matches('/');
    let path = url
        .path()
        .strip_prefix(prefix)?
        .strip_prefix('/')?
        .trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if path.contains("/-/") || path.contains('%') {
        return None;
    }
    let (owner, repo) = path.rsplit_once('/')?;
    (!owner.is_empty() && !repo.is_empty()).then(|| RepoRef {
        host: "gitlab".into(),
        owner: owner.to_owned(),
        repo: repo.to_owned(),
    })
}

/// Whose hook a delivery came through.
enum Through {
    /// A team's watch (`p_vcs_gitlab.watches`): the Zero data-repo watch of spec 005.
    Team(TeamWatch),
    /// A webhook a workspace connection installed (spec 029 / H08): `sources` keeps its secret.
    Connection(ever_one_vcs_api::InstalledHook),
}

/// Finds the hook and checks the secret. An unknown hook and a wrong secret answer alike
/// (`None`): which repositories are watched never leaks.
async fn authenticate(
    gl: &GitLab,
    hook_id: &str,
    presented: &str,
) -> Result<Option<Through>, OneError> {
    let row = sqlx::query(
        "SELECT id, workspace_id, project_id, account_id, path, secret_hash
           FROM p_vcs_gitlab.watches WHERE id = $1 AND workspace_id IS NOT NULL",
    )
    .bind(hook_id)
    .fetch_optional(&gl.0.pool)
    .await
    .map_err(pg)?;
    if let Some(row) = row {
        let expected: String = row.try_get("secret_hash").map_err(pg)?;
        let presented = ever_one_auth::tokens::hash(presented);
        if expected.is_empty() || !ever_one_auth::tokens::constant_time_eq(&presented, &expected) {
            return Ok(None);
        }
        let w = team_watch(&row)?;
        return Ok(Some(Through::Team(w)));
    }
    let Some(hook) = gl.0.hooks.find("gitlab", hook_id).await? else {
        return Ok(None);
    };
    let verified =
        !presented.is_empty() && ever_one_auth::tokens::constant_time_eq(presented, &hook.secret);
    gl.0.hooks.delivered("gitlab", hook_id, verified).await?;
    Ok(verified.then_some(Through::Connection(hook)))
}

/// A verified delivery → `vcs.push`, `vcs.tag` or `vcs.pull_request` for the hook's workspace.
#[allow(
    clippy::too_many_lines,
    reason = "one linear delivery: find, verify, dedupe, collect paths, publish"
)]
async fn receive(
    gl: &GitLab,
    hook_id: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<(StatusCode, &'static str), OneError> {
    let header = |k: &str| {
        headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
    };
    let Some(through) = authenticate(gl, hook_id, header("x-gitlab-token")).await? else {
        return Ok((StatusCode::UNAUTHORIZED, "bad token"));
    };
    let Ok(event) = serde_json::from_slice::<Value>(body) else {
        return Ok((StatusCode::BAD_REQUEST, "not JSON"));
    };
    let kind = header("x-gitlab-event");
    if !matches!(
        kind,
        "Push Hook" | "Tag Push Hook" | "Merge Request Hook" | "Note Hook"
    ) {
        return Ok((StatusCode::OK, "not a push, a tag or a merge request"));
    }
    let project = event.pointer("/project/id").and_then(Value::as_i64);
    let path = event
        .pointer("/project/path_with_namespace")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let workspace = match &through {
        Through::Team(w) => {
            if project != Some(w.project_id) {
                return Ok((StatusCode::OK, "not this watch's project"));
            }
            if path.contains('/') {
                // A renamed or moved project keeps its watch.
                sqlx::query(
                    "UPDATE p_vcs_gitlab.watches SET path = $2 WHERE id = $1 AND path <> $2",
                )
                .bind(&w.id)
                .bind(path)
                .execute(&gl.0.pool)
                .await
                .map_err(pg)?;
            }
            w.workspace
        }
        Through::Connection(hook) => {
            // The hook was installed on one project: another project's events are not its.
            if let Some(expected) = &hook.repo_external_id
                && project.map(|p| p.to_string()).as_ref() != Some(expected)
            {
                return Ok((StatusCode::OK, "not this hook's project"));
            }
            hook.workspace
        }
    };
    // GitLab sends one event UUID to every hook of a project: deduplicate per hook.
    let delivery = header("x-gitlab-event-uuid").to_owned();
    let dedupe = if delivery.is_empty() {
        String::new()
    } else {
        format!("{hook_id}:{delivery}")
    };
    if !dedupe.is_empty() {
        let seen: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM p_vcs_gitlab.deliveries WHERE delivery_id = $1)",
        )
        .bind(&dedupe)
        .fetch_one(&gl.0.pool)
        .await
        .map_err(pg)?;
        if seen {
            return Ok((StatusCode::OK, "already received"));
        }
    }
    let meta = events::Meta {
        installation: format!("hook:{hook_id}"),
        workspace,
        delivery: &delivery,
    };
    let (event_type, data, answer) = if kind == "Merge Request Hook" || kind == "Note Hook" {
        let parsed = if kind == "Note Hook" {
            events::note_of(&event, &meta)
        } else {
            events::merge_request_of(&event, &meta)
        };
        let Some(mr) = parsed else {
            return Ok((StatusCode::OK, "merge request action ignored"));
        };
        (
            ever_one_vcs_api::PULL_REQUEST_EVENT,
            serde_json::to_value(&mr).map_err(OneError::internal)?,
            "merge request accepted",
        )
    } else {
        let Some((mut push, mut details, tag)) = events::push_of(&event, &meta) else {
            return Ok((StatusCode::OK, "not a branch or tag push"));
        };
        // GitLab lists at most 20 commits: a bigger push to a team's watch is diffed — before any
        // transaction opens, and briefly (the hook answers within GitLab's timeout; the
        // reconciler covers a miss). A connection's hook leaves the comparison to the routing,
        // which reads with the connection's own credential.
        if details.files_truncated
            && !tag
            && let Through::Team(w) = &through
            && let Ok(Some(token)) = gl.watch_token(w).await
            && let Ok(Ok(Some(compared))) = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                gl.0.api.compare_at(
                    &token,
                    &w.project_id.to_string(),
                    &push.before,
                    &push.head_sha,
                ),
            )
            .await
        {
            push.files = compared;
            details.files_truncated = false;
        }
        if tag {
            (
                ever_one_vcs_api::TAG_EVENT,
                ever_one_vcs_api::source::push_payload(&push, &details)?,
                "tag accepted",
            )
        } else {
            (
                PUSH_EVENT,
                ever_one_vcs_api::source::push_payload(&push, &details)?,
                "push accepted",
            )
        }
    };
    let mut tx = gl.0.pool.begin().await.map_err(pg)?;
    if !dedupe.is_empty() {
        let fresh = sqlx::query(
            "INSERT INTO p_vcs_gitlab.deliveries (delivery_id) VALUES ($1) ON CONFLICT DO NOTHING",
        )
        .bind(&dedupe)
        .execute(&mut *tx)
        .await
        .map_err(pg)?
        .rows_affected()
            == 1;
        if !fresh {
            return Ok((StatusCode::OK, "already received"));
        }
    }
    OutboxWriter::append(&mut tx, &PendingEvent::new("vcs:gitlab", event_type, data))
        .await
        .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    // Deliveries only matter within GitLab's retry window.
    let _ = sqlx::query(
        "DELETE FROM p_vcs_gitlab.deliveries WHERE delivery_id IN (
             SELECT delivery_id FROM p_vcs_gitlab.deliveries
              WHERE received_at < now() - interval '7 days' LIMIT 100)",
    )
    .execute(&gl.0.pool)
    .await;
    Ok((StatusCode::OK, answer))
}

/// The plugin.
#[derive(Default)]
pub struct GitLabPlugin {
    gl: OnceLock<Option<GitLab>>,
}

impl GitLabPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for GitLabPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// The connect flow's OAuth round trip (spec 010).
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[ever_one_plugin_api::CoreAccess::OAuthStates]
    }

    fn sealed_columns(&self) -> &'static [ever_one_plugin_api::SealedColumn] {
        &[
            ever_one_plugin_api::SealedColumn {
                table: "p_vcs_gitlab.connections",
                column: "access_token",
                key: &["account_id"],
                aad: "vcs-gitlab:access:{account_id}",
                seals_plain: false,
            },
            ever_one_plugin_api::SealedColumn {
                table: "p_vcs_gitlab.connections",
                column: "refresh_token",
                key: &["account_id"],
                aad: "vcs-gitlab:refresh:{account_id}",
                seals_plain: false,
            },
        ]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_vcs_gitlab",
            migrations: MIGRATIONS,
        })
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let cfg = |k: &str| {
            cx.config()
                .get(k)
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let (Some(client_id), Some(client_secret)) = (
            cfg("client_id").or_else(|| env("GITLAB_CLIENT_ID")),
            cfg("client_secret").or_else(|| env("GITLAB_CLIENT_SECRET")),
        ) else {
            let _ = self.gl.set(None);
            return Ok(());
        };
        let r = cx.resources();
        let base = cfg("url")
            .or_else(|| env("GITLAB_URL"))
            .unwrap_or_else(|| "https://gitlab.com".into())
            .trim_end_matches('/')
            .to_owned();
        let gl = GitLab(Arc::new(Inner {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            sealer: r.require::<Arc<Sealer>>(MANIFEST.id)?,
            api: Api {
                // R14: only the hosts the manifest declares, and a self-hosted GitLab.
                http: ever_one_outbound::builder(&MANIFEST, [&base])
                    .timeout(std::time::Duration::from_secs(20))
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .map_err(|e| {
                        ever_one_plugin_api::PluginError::init(MANIFEST.id, e.to_string())
                    })?,
                base,
            },
            client_id,
            client_secret,
            public_url: r
                .get::<PublicUrl>()
                .unwrap_or_else(|| PublicUrl("http://localhost:8970".into())),
            hooks: r.get::<SourceHooks>().unwrap_or_default(),
        }));
        r.require::<VcsProviders>(MANIFEST.id)?
            .register(Arc::new(gl.clone()));
        let _ = self.gl.set(Some(gl));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

impl HttpSurface for GitLabPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(Some(gl)) = self.gl.get().cloned() else {
            return Router::new().route("/status", get(dormant_status));
        };
        Router::new()
            .route("/status", get(status))
            .route("/connect", get(connect))
            .route("/callback", get(callback))
            .route("/connection", delete(disconnect))
            .route("/owners", get(owners))
            .route("/repos", get(repos))
            .with_state(gl)
    }

    fn root_router(&self) -> Option<Router> {
        let Some(Some(gl)) = self.gl.get().cloned() else {
            return None;
        };
        Some(
            Router::new()
                .route("/v1/hooks/gitlab/{watch}", post(hook))
                .with_state(gl),
        )
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn diffs_become_changed_files() {
        let diffs = json!([
            { "new_path": "a.md", "old_path": "a.md", "new_file": true },
            { "new_path": "b.md", "old_path": "b.md", "deleted_file": true },
            { "new_path": "c2.md", "old_path": "c.md", "renamed_file": true },
            { "new_path": "d.md", "old_path": "d.md" }
        ]);
        let f = super::api::changed_of(&diffs);
        assert_eq!(f.added, ["a.md", "c2.md"]);
        assert_eq!(f.removed, ["b.md", "c.md"]);
        assert_eq!(f.modified, ["d.md"]);
        assert_eq!(super::api::enc("group/sub/repo"), "group%2Fsub%2Frepo");
    }

    #[test]
    fn project_urls_belong_to_the_instance() {
        let parse = super::parse_project_url;
        let r = parse(
            "https://gitlab.com",
            "https://gitlab.com/group/sub/site.git/",
        )
        .unwrap();
        assert_eq!((r.owner.as_str(), r.repo.as_str()), ("group/sub", "site"));
        let r = parse(
            "https://code.example.com/gitlab",
            "https://code.example.com/gitlab/g/r",
        )
        .unwrap();
        assert_eq!((r.owner.as_str(), r.repo.as_str()), ("g", "r"));
        // Another host, port, scheme or path prefix is not this instance.
        assert!(parse("https://gitlab.com", "https://gitlab.com.evil.io/g/r").is_none());
        assert!(parse("https://gitlab.com", "https://gitlab.com:8443/g/r").is_none());
        assert!(parse("https://gitlab.com", "http://gitlab.com/g/r").is_none());
        assert!(
            parse(
                "https://code.example.com/gitlab",
                "https://code.example.com/gitlabx/g/r"
            )
            .is_none()
        );
        assert!(parse("https://gitlab.com", "https://gitlab.com/g/r/-/tree/main").is_none());
        assert!(parse("https://gitlab.com", "https://gitlab.com/solo").is_none());
    }
}
