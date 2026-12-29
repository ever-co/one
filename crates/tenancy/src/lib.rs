//! `ever-one-tenancy` — workspaces, memberships, roles, invitations, and `authorize()`.
//!
//! One evaluator decides every permission question for every surface (HTTP, real-time topics,
//! the assistant, MCP): [`TenancyAuthorizer`], the implementation of
//! [`ever_one_core::Authorizer`]. A non-member gets **not found** (a workspace's existence never
//! leaks); a member without the permission gets **forbidden**.
//!
//! Spec 044 / H23 adds **role bindings** ([`bindings`]): rights inside a project, environment,
//! resource or compute target, for an account or a group, evaluated by
//! [`Authorizer::authorize_scoped`] and, for lists, [`TenancyAuthorizer::visible`].

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod access;
pub mod bindings;
pub mod conditions;
pub mod custom_roles;
pub mod groups;
pub mod invitations;
pub mod levels;
pub mod roles;
pub mod support;
pub mod workspaces;

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{AccessScope, AccountId, Authorizer, OneError, Principal, WorkspaceId};
use ever_one_db::PgPool;
use sqlx::Row;

pub use access::Access;
pub use bindings::{Decision, ScopeFilter};
pub use roles::Catalog;

/// The tenancy schema.
pub const MIGRATIONS: &[ever_one_plugin_api::Migration] = &[
    ever_one_plugin_api::Migration {
        version: 20_261_020_100_100,
        name: "tenancy",
        sql: include_str!("../migrations/20261020100100_tenancy.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_113_100_000,
        name: "access_bindings",
        sql: include_str!("../migrations/20261113100000_access_bindings.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_116_120_100,
        name: "support_grant_hours",
        sql: include_str!("../migrations/20261116120100_support_grant_hours.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_123_200_100,
        name: "require_second_factor",
        sql: include_str!("../migrations/20261123200100_require_second_factor.sql"),
    },
];

/// The tenancy migration set (bookkept under `core`).
#[must_use]
pub const fn migration_set() -> ever_one_plugin_api::MigrationSet {
    ever_one_plugin_api::MigrationSet {
        schema: "core",
        migrations: MIGRATIONS,
    }
}

/// Who an account is to an approval rule ([`TenancyAuthorizer::approver`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Approver {
    /// A live person: not a service account, not deleted.
    pub person: bool,
    /// The groups of the workspace the account is in, as `(id, name)`.
    pub groups: Vec<(String, String)>,
    /// For a session, when its person last proved who they are: the sign-in, or a later proof
    /// of a method on the same session (a single sign-on step-up). `None` for any other principal.
    pub proven_at: Option<time::OffsetDateTime>,
}

/// What an API key that started long-running work is now ([`TenancyAuthorizer::api_key_standing`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyStanding {
    /// Usable and unrestricted.
    Live,
    /// Revoked, expired or gone.
    Ended,
    /// Paused by its owner: it answers 401 `key_paused` until resumed.
    Paused,
    /// Restricted to some scopes: it may not act on the whole workspace (H23 decision 15).
    Restricted,
}

/// The permission evaluator.
#[derive(Clone)]
pub struct TenancyAuthorizer {
    pool: PgPool,
    catalog: Arc<Catalog>,
}

impl TenancyAuthorizer {
    /// An evaluator over the tenancy tables and the permission catalog.
    #[must_use]
    pub fn new(pool: PgPool, catalog: Arc<Catalog>) -> Self {
        Self { pool, catalog }
    }

    /// The catalog.
    #[must_use]
    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    /// The tokens `principal` may use somewhere in `workspace` (spec 044 / H23): what it holds in
    /// the workspace ([`Self::effective_permissions`]) and each hosting token a role binding grants
    /// it on some object, narrowed as every check narrows it (a key's scopes, a workflow's
    /// permissions, the team's sign-in requirement). What a listing of actions offers; each call
    /// is still checked on its object. `None` = not a member.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn permitted_anywhere(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
    ) -> Result<Option<BTreeSet<String>>, OneError> {
        let Some(mut held) = self.effective_permissions(principal, workspace).await? else {
            return Ok(None);
        };
        let (role, loaded, scopes) = match self.holder(principal, workspace).await {
            Ok(Some(holder)) => holder,
            // A sign-in the team does not accept reaches nothing through bindings either.
            Ok(None) | Err(OneError::Forbidden(_)) => return Ok(Some(held)),
            Err(e) => return Err(e),
        };
        let restrict = self.restrict_of(principal).await?;
        if loaded.is_empty() && restrict.is_empty() {
            return Ok(Some(held));
        }
        let holder = bindings::Holder {
            role: &role,
            bindings: &loaded,
            key_scopes: &scopes,
        };
        if !restrict.is_empty() {
            // Decision 15: a restricted key uses no workspace-wide token, only what it reaches
            // inside its scopes.
            held.clear();
        }
        for (token, _) in self.catalog.scoped() {
            let reached = match bindings::restrict_filter(
                bindings::reach(&self.catalog, &holder, token),
                &restrict,
            ) {
                ScopeFilter::All => true,
                ScopeFilter::Only(reaches) => !reaches.is_empty(),
            };
            if reached && bindings::anywhere(&self.catalog, &holder, token) == Decision::Allow {
                held.insert(token.to_owned());
            }
        }
        Ok(Some(held))
    }

    /// The tokens `account` holds somewhere in `workspace` (spec 044 / H23): its role's, and each
    /// hosting token a role binding of its (or of a group of its) grants on some object. What the
    /// action listings offer (`/v1/actions`, MCP tools, the assistant's tools); each call is still
    /// checked on its object. `None` = not a member.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn held_anywhere(
        &self,
        workspace: WorkspaceId,
        account: AccountId,
    ) -> Result<Option<BTreeSet<String>>, OneError> {
        let Some(mut held) = self.permissions_of(workspace, account).await? else {
            return Ok(None);
        };
        let loaded = {
            let mut conn = self.pool.acquire().await.map_err(upstream)?;
            bindings::load(&mut conn, workspace, &account.to_string())
                .await
                .map_err(upstream)?
        };
        if loaded.is_empty() {
            return Ok(Some(held));
        }
        let role = held.clone();
        let holder = bindings::Holder {
            role: &role,
            bindings: &loaded,
            key_scopes: &[],
        };
        for (token, _) in self.catalog.scoped() {
            if bindings::anywhere(&self.catalog, &holder, token) == Decision::Allow {
                held.insert(token.to_owned());
            }
        }
        Ok(Some(held))
    }

    /// Every permission `account` holds in `workspace` (`None` = not a member).
    ///
    /// # Errors
    /// Storage failures.
    pub async fn permissions_of(
        &self,
        workspace: WorkspaceId,
        account: AccountId,
    ) -> Result<Option<BTreeSet<String>>, OneError> {
        let mut conn = self.pool.acquire().await.map_err(upstream)?;
        let Some(role) = workspaces::acting_role_of(&mut conn, workspace, account)
            .await
            .map_err(OneError::from)?
        else {
            // Spec 044 / H23 decision 25: staff under a live support grant hold no token of the
            // team, not even a guest's; the grant's bindings are their only rights.
            let grant = support::active(&mut conn, workspace, account)
                .await
                .map_err(upstream)?;
            return Ok(grant.map(|_| BTreeSet::new()));
        };
        if roles::is_base(&role) {
            return Ok(Some(self.catalog.grants_of(&role)));
        }
        let custom = custom_roles::permissions(&mut conn, workspace, &role)
            .await
            .map_err(OneError::from)?
            .unwrap_or_default();
        Ok(Some(
            custom
                .into_iter()
                .filter(|t| self.catalog.contains(t))
                .collect(),
        ))
    }

    /// Whether `account` holds `permission` on the object at `scope` through its team role or its
    /// role bindings (its groups' included): the account's own reach, without a request's key
    /// scopes or the team's sign-in rules. Who a notice may reach (spec 038 / H17 decision 12).
    ///
    /// # Errors
    /// Storage failures.
    pub async fn account_reaches(
        &self,
        workspace: WorkspaceId,
        account: AccountId,
        permission: &str,
        scope: &AccessScope,
    ) -> Result<bool, OneError> {
        let Some(role) = self.permissions_of(workspace, account).await? else {
            return Ok(false);
        };
        if role.contains(permission) {
            return Ok(true);
        }
        let held = {
            let mut conn = self.pool.acquire().await.map_err(upstream)?;
            bindings::load(&mut conn, workspace, &account.to_string())
                .await
                .map_err(upstream)?
        };
        Ok(bindings::granted_by(&self.catalog, &role, &held, permission, scope).is_some())
    }

    /// How many people of `workspace` are builders (spec 001 D18, as spec 013 refines it): their
    /// role grants more than read ([`roles::is_builder`]), or a role binding of theirs (or of a
    /// group they are in) does (spec 044 / H23 decision 11). Viewers, guests without such a binding
    /// and read-only custom roles are free. For display only; the server classifies each heartbeat
    /// on its own.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn builder_count(&self, workspace: WorkspaceId) -> Result<i64, OneError> {
        let mut conn = self.pool.acquire().await.map_err(upstream)?;
        // Service accounts are never builders (decision 11): they send no app heartbeat.
        let rows = sqlx::query(
            "SELECT m.account_id, m.role FROM one_memberships m
               JOIN one_accounts a ON a.id = m.account_id
              WHERE m.workspace_id = $1 AND a.kind = 'person'",
        )
        .bind(workspace.to_string())
        .fetch_all(&mut *conn)
        .await
        .map_err(upstream)?;
        let through_bindings = self.binding_builders(&mut conn, workspace).await?;
        let mut by_role: std::collections::BTreeMap<String, bool> =
            std::collections::BTreeMap::new();
        let mut builders = 0_i64;
        for row in rows {
            let account: String = row.try_get("account_id").map_err(upstream)?;
            let role: String = row.try_get("role").map_err(upstream)?;
            let builds = if let Some(builds) = by_role.get(&role) {
                *builds
            } else {
                let granted: BTreeSet<String> = if roles::is_base(&role) {
                    self.catalog.grants_of(&role)
                } else {
                    custom_roles::permissions(&mut conn, workspace, &role)
                        .await
                        .map_err(OneError::from)?
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|t| self.catalog.contains(t))
                        .collect()
                };
                let builds = roles::is_builder(&granted);
                by_role.insert(role, builds);
                builds
            };
            if builds || through_bindings.contains(&account) {
                builders = builders.saturating_add(1);
            }
        }
        Ok(builders)
    }

    /// The accounts of `workspace` a role binding makes builders (directly or through a group).
    async fn binding_builders(
        &self,
        conn: &mut sqlx::PgConnection,
        workspace: WorkspaceId,
    ) -> Result<BTreeSet<String>, OneError> {
        let all = bindings::of_workspace(conn, workspace)
            .await
            .map_err(upstream)?;
        let mut accounts = BTreeSet::new();
        let mut groups = BTreeSet::new();
        for binding in all.iter().filter(|b| b.grant.builds(&self.catalog)) {
            match &binding.subject {
                bindings::Subject::Account(id) => {
                    accounts.insert(id.clone());
                }
                bindings::Subject::Group(id) => {
                    groups.insert(id.clone());
                }
            }
        }
        if !groups.is_empty() {
            let members: Vec<String> = sqlx::query_scalar(
                "SELECT DISTINCT account_id FROM one_group_members WHERE group_id = ANY($1)",
            )
            .bind(groups.into_iter().collect::<Vec<_>>())
            .fetch_all(&mut *conn)
            .await
            .map_err(upstream)?;
            accounts.extend(members);
        }
        Ok(accounts)
    }

    /// Who `account` is to an approval rule of `workspace` (spec 044 / H23 decision 18): whether it
    /// is a live person (service accounts never approve), the groups of `workspace` it is in, as
    /// `(id, name)`, and when `session` (if any) last proved who they are.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn approver(
        &self,
        workspace: WorkspaceId,
        account: AccountId,
        session: Option<ever_one_core::SessionId>,
    ) -> Result<Approver, OneError> {
        let mut conn = self.pool.acquire().await.map_err(upstream)?;
        let proven_at: Option<time::OffsetDateTime> = match session {
            Some(session) => sqlx::query_scalar(
                "SELECT greatest(s.created_at, (SELECT max(p.proven_at) FROM one_session_proofs p
                                                 WHERE p.session_id = s.id))
                   FROM one_sessions s WHERE s.id = $1 AND s.account_id = $2",
            )
            .bind(session.to_string())
            .bind(account.to_string())
            .fetch_optional(&mut *conn)
            .await
            .map_err(upstream)?,
            None => None,
        };
        let person: Option<bool> = sqlx::query_scalar(
            "SELECT kind = 'person' FROM one_accounts WHERE id = $1 AND deleted_at IS NULL",
        )
        .bind(account.to_string())
        .fetch_optional(&mut *conn)
        .await
        .map_err(upstream)?;
        let groups: Vec<(String, String)> = sqlx::query_as(
            "SELECT g.id, g.name FROM one_group_members m JOIN one_groups g ON g.id = m.group_id
              WHERE g.workspace_id = $1 AND m.account_id = $2",
        )
        .bind(workspace.to_string())
        .bind(account.to_string())
        .fetch_all(&mut *conn)
        .await
        .map_err(upstream)?;
        Ok(Approver {
            person: person.unwrap_or(false),
            groups,
            proven_at,
        })
    }

    /// Whether a role binding makes `account` a builder in `workspace` (H23 decision 11): a
    /// `guest` with a `developer` binding builds. The heartbeat asks this when the role alone
    /// does not make the member one.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn builds_through_bindings(
        &self,
        workspace: WorkspaceId,
        account: AccountId,
    ) -> Result<bool, OneError> {
        let mut conn = self.pool.acquire().await.map_err(upstream)?;
        let held = bindings::load(&mut conn, workspace, &account.to_string())
            .await
            .map_err(upstream)?;
        Ok(held.iter().any(|b| b.grant.builds(&self.catalog)))
    }

    /// What a scoped decision is made from: the role's grant, the bindings, a key's scopes.
    /// `Ok(None)` = not a member of `workspace` (or a key or SSO session bound to another).
    async fn holder(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
    ) -> Result<Option<(BTreeSet<String>, Vec<bindings::Binding>, Vec<String>)>, OneError> {
        let Some(account) = principal.account() else {
            return Err(OneError::forbidden("sign in required"));
        };
        if principal
            .bound_workspace()
            .is_some_and(|bound| bound != workspace)
        {
            return Ok(None);
        }
        let Some(role) = self.permissions_of(workspace, account).await? else {
            return Ok(None);
        };
        self.check_sign_in_method(principal, workspace).await?;
        let held = {
            let mut conn = self.pool.acquire().await.map_err(upstream)?;
            bindings::load(&mut conn, workspace, &account.to_string())
                .await
                .map_err(upstream)?
        };
        let scopes = match principal {
            Principal::ApiKey { key, .. } => self.key_scopes(key).await?,
            Principal::Workflow { permissions, .. } => workflow_scopes(permissions),
            _ => Vec::new(),
        };
        Ok(Some((role, held, scopes)))
    }

    /// Which objects of `workspace` `principal` may act on with `permission` (H23 decision 9):
    /// [`ScopeFilter::All`] when the workspace role grants it, else the scopes its bindings reach.
    /// A list applies it with [`ScopeFilter::sql_clause`].
    ///
    /// # Errors
    /// [`OneError::NotFound`] for a non-member; [`OneError::Forbidden`] for an anonymous principal
    /// or a sign-in the team does not accept; storage failures.
    pub async fn visible(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        permission: &str,
    ) -> Result<ScopeFilter, OneError> {
        let Some((role, held, scopes)) = self.holder(principal, workspace).await? else {
            return Err(OneError::not_found("workspace"));
        };
        let restrict = self.restrict_of(principal).await?;
        Ok(bindings::restrict_filter(
            bindings::reach(
                &self.catalog,
                &bindings::Holder {
                    role: &role,
                    bindings: &held,
                    key_scopes: &scopes,
                },
                permission,
            ),
            &restrict,
        ))
    }
}

impl TenancyAuthorizer {
    /// A workspace's sign-in requirement (rule R24, spec 011): an installation-wide login provider
    /// id, or `sso:<config>` for the team's own identity provider.
    ///
    /// - A browser session (account-wide or bound) passes when it signed in with the method or
    ///   holds an unexpired proof of it; otherwise [`OneError::SsoRequired`], which the app turns
    ///   into its gate.
    /// - An API key passes only when it was issued under the requirement (spec 011 D9): keys issued
    ///   before the team required it stop working.
    /// - The assistant is unchanged: its next turn re-checks with the person's session.
    ///
    /// A workspace that requires a second factor (spec 044 decision 26a) refuses a person who
    /// holds none, whatever they act through (a session, their key, a workflow they saved), with
    /// [`OneError::SecondFactorRequired`]: they reach only the enrolment of one, which is not a
    /// workspace's. Service accounts are exempt.
    async fn check_sign_in_method(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
    ) -> Result<(), OneError> {
        let mut conn = self.pool.acquire().await.map_err(upstream)?;
        let rules = workspaces::sign_in_rules(&mut conn, workspace)
            .await
            .map_err(OneError::from)?;
        if rules.require_second_factor
            && let Some(account) = principal.account()
        {
            let lacking: bool = sqlx::query_scalar(
                "SELECT kind = 'person' AND NOT has_second_factor FROM one_accounts WHERE id = $1",
            )
            .bind(account.to_string())
            .fetch_optional(&mut *conn)
            .await
            .map_err(upstream)?
            .unwrap_or(false);
            if lacking {
                return Err(OneError::SecondFactorRequired);
            }
        }
        let Some(required) = rules.sso_provider else {
            return Ok(());
        };
        if let Some(session) = principal.session() {
            if !ever_one_auth::sessions::satisfies(&mut conn, session, &required)
                .await
                .map_err(OneError::from)?
            {
                return Err(OneError::SsoRequired(required));
            }
        } else if let Principal::ApiKey { key, .. } = principal
            && ever_one_auth::api_keys::method_of(&mut conn, key)
                .await
                .map_err(OneError::from)?
                .as_deref()
                != Some(required.as_str())
        {
            return Err(OneError::forbidden(
                "this key was issued before the team required its sign-in method; issue a new one",
            ));
        } else if let Principal::Workflow { sign_in_method, .. } = principal
            && sign_in_method.as_deref() != Some(required.as_str())
        {
            // Spec 082 / H61: a workflow keeps the sign-in it was saved from, as a key does.
            return Err(OneError::forbidden(
                "this workflow was saved before the team required its sign-in method; save it again after signing in that way",
            ));
        }
        Ok(())
    }

    /// The sign-in method a new key issued by `principal` in `workspace` records (spec 011 D9):
    /// the team's requirement when the principal satisfies it, otherwise the session's own
    /// method (or the issuing key's).
    ///
    /// # Errors
    /// Storage failures.
    pub async fn satisfied_method(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
    ) -> Result<Option<String>, OneError> {
        let mut conn = self.pool.acquire().await.map_err(upstream)?;
        let required = workspaces::sso_required(&mut conn, workspace)
            .await
            .map_err(OneError::from)?;
        if let Some(session) = principal.session() {
            if let Some(required) = required
                && ever_one_auth::sessions::satisfies(&mut conn, session, &required)
                    .await
                    .map_err(OneError::from)?
            {
                return Ok(Some(required));
            }
            return ever_one_auth::sessions::method_of(&mut conn, session)
                .await
                .map_err(OneError::from);
        }
        if let Principal::ApiKey { key, .. } = principal {
            return ever_one_auth::api_keys::method_of(&mut conn, key)
                .await
                .map_err(OneError::from);
        }
        if let Principal::Workflow { sign_in_method, .. } = principal {
            return Ok(sign_in_method.clone());
        }
        Ok(None)
    }

    /// Until when a browser session satisfies `method`: the session's own expiry when it signed in
    /// with it, else its proof's (spec 011 D6). Grants and keys issued under a team's SSO never
    /// outlive it. `None` when it does not satisfy it, or for other principals.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn method_expiry(
        &self,
        principal: &Principal,
        method: &str,
    ) -> Result<Option<time::OffsetDateTime>, OneError> {
        let Some(session) = principal.session() else {
            return Ok(None);
        };
        let mut conn = self.pool.acquire().await.map_err(upstream)?;
        sqlx::query_scalar(
            "SELECT CASE WHEN s.auth_method = $2 THEN s.expires_at
                         ELSE (SELECT p.expires_at FROM one_session_proofs p
                                WHERE p.session_id = s.id AND p.method = $2
                                  AND p.expires_at > now()) END
               FROM one_sessions s WHERE s.id = $1",
        )
        .bind(session.to_string())
        .bind(method)
        .fetch_optional(&mut *conn)
        .await
        .map(Option::flatten)
        .map_err(upstream)
    }

    /// Whether a session, named by id (an approval stored for later), is still live and still
    /// satisfies `method`: signed in with it, or holding an unexpired proof of it (spec 011 D9).
    /// A code approved under a team's SSO mints nothing once that sign-in was revoked.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn session_satisfies(
        &self,
        session: ever_one_core::SessionId,
        method: &str,
    ) -> Result<bool, OneError> {
        let mut conn = self.pool.acquire().await.map_err(upstream)?;
        sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM one_sessions s
                  WHERE s.id = $1 AND s.revoked_at IS NULL AND s.expires_at > now()
                    AND (s.auth_method = $2 OR EXISTS (
                         SELECT 1 FROM one_session_proofs p
                          WHERE p.session_id = s.id AND p.method = $2 AND p.expires_at > now())))",
        )
        .bind(session.to_string())
        .bind(method)
        .fetch_one(&mut *conn)
        .await
        .map_err(upstream)
    }

    /// Whether `principal` may lift `workspace`'s sign-in requirement without satisfying it
    /// (spec 011 D8): the owner, from any browser session. Everyone else must pass the check, so
    /// a broken identity provider never locks the owner out of turning it off.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn may_lift_sign_in_requirement(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
    ) -> Result<bool, OneError> {
        let (Some(account), true) = (principal.account(), principal.is_browser()) else {
            return Ok(false);
        };
        if principal
            .bound_workspace()
            .is_some_and(|bound| bound != workspace)
        {
            return Ok(false);
        }
        let mut conn = self.pool.acquire().await.map_err(upstream)?;
        Ok(workspaces::role_of(&mut conn, workspace, account)
            .await
            .map_err(OneError::from)?
            .as_deref()
            == Some("owner"))
    }

    /// Whether `account` holds a confirmed second factor (spec 044 decision 26a).
    ///
    /// # Errors
    /// Storage failures.
    pub async fn has_second_factor(&self, account: AccountId) -> Result<bool, OneError> {
        let mut conn = self.pool.acquire().await.map_err(upstream)?;
        Ok(sqlx::query_scalar::<_, bool>(
            "SELECT has_second_factor FROM one_accounts WHERE id = $1 AND deleted_at IS NULL",
        )
        .bind(account.to_string())
        .fetch_optional(&mut *conn)
        .await
        .map_err(upstream)?
        .unwrap_or(false))
    }

    /// A key's `restrict` scopes (spec 044 / H23 decision 15); none for every other principal.
    async fn restrict_of(
        &self,
        principal: &Principal,
    ) -> Result<Vec<bindings::ScopeRef>, OneError> {
        let Principal::ApiKey { key, .. } = principal else {
            return Ok(Vec::new());
        };
        let mut conn = self.pool.acquire().await.map_err(upstream)?;
        let restrict: Option<serde_json::Value> =
            sqlx::query_scalar("SELECT restrict FROM one_api_keys WHERE id = $1")
                .bind(key)
                .fetch_optional(&mut *conn)
                .await
                .map_err(upstream)?
                .flatten();
        let Some(serde_json::Value::Array(entries)) = restrict else {
            return Ok(Vec::new());
        };
        // An entry the evaluator cannot read narrows to nothing rather than to everything.
        Ok(entries
            .iter()
            .map(|e| {
                bindings::ScopeRef::from_restrict(e)
                    .unwrap_or_else(|| bindings::ScopeRef::Target("-:unreadable".into()))
            })
            .collect())
    }

    async fn key_scopes(&self, key: &str) -> Result<Vec<String>, OneError> {
        let mut conn = self.pool.acquire().await.map_err(upstream)?;
        let row = sqlx::query("SELECT scopes FROM one_api_keys WHERE id = $1")
            .bind(key)
            .fetch_optional(&mut *conn)
            .await
            .map_err(upstream)?;
        match row {
            Some(r) => r.try_get("scopes").map_err(upstream),
            None => Ok(Vec::new()),
        }
    }

    /// Whether an API key is still usable (not revoked, not expired, not paused).
    async fn key_alive(&self, key: &str) -> Result<bool, OneError> {
        let mut conn = self.pool.acquire().await.map_err(upstream)?;
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM one_api_keys WHERE id = $1 AND revoked_at IS NULL
                             AND (expires_at IS NULL OR expires_at > now())
                             AND paused_at IS NULL)",
        )
        .bind(key)
        .fetch_one(&mut *conn)
        .await
        .map_err(upstream)
    }

    /// What an API key, named by id, is now: work a key started that outlives its request (a
    /// deploy flow's program, spec 083) asks before each step, since [`Authorizer::authorize`]
    /// reads the key's scopes, not its life. One query: ended (revoked, expired or gone), paused
    /// (H23 decision 15: it answers 401 `key_paused`), restricted to some scopes (decision 15: it
    /// may not act on the whole workspace), or live.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn api_key_standing(&self, key: &str) -> Result<KeyStanding, OneError> {
        let mut conn = self.pool.acquire().await.map_err(upstream)?;
        let row: Option<(bool, bool, bool)> = sqlx::query_as(
            "SELECT revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now()),
                    paused_at IS NOT NULL,
                    CASE WHEN jsonb_typeof(restrict) = 'array'
                         THEN jsonb_array_length(restrict) > 0 ELSE false END
               FROM one_api_keys WHERE id = $1",
        )
        .bind(key)
        .fetch_optional(&mut *conn)
        .await
        .map_err(upstream)?;
        Ok(match row {
            None | Some((false, _, _)) => KeyStanding::Ended,
            Some((true, true, _)) => KeyStanding::Paused,
            Some((true, false, true)) => KeyStanding::Restricted,
            Some((true, false, false)) => KeyStanding::Live,
        })
    }

    /// Whether a browser session, named by id, is still live (not signed out or revoked, not
    /// expired, its account not deleted): as [`TenancyAuthorizer::api_key_standing`], for work a
    /// session started.
    ///
    /// # Errors
    /// Storage failures.
    pub async fn session_live(&self, session: &str) -> Result<bool, OneError> {
        let mut conn = self.pool.acquire().await.map_err(upstream)?;
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM one_sessions s
                             WHERE s.id = $1 AND s.revoked_at IS NULL AND s.expires_at > now()
                               AND EXISTS (SELECT 1 FROM one_accounts a
                                            WHERE a.id = s.account_id AND a.deleted_at IS NULL))",
        )
        .bind(session)
        .fetch_one(&mut *conn)
        .await
        .map_err(upstream)
    }

    /// Whether the API key `key` still works (not revoked, not expired, not paused): a workflow
    /// saved with a key runs only while it does (spec 082 / H61).
    ///
    /// # Errors
    /// Storage failures.
    pub async fn key_usable(&self, key: &str) -> Result<bool, OneError> {
        self.key_alive(key).await
    }

    /// [`Authorizer::authorize`] for each of `tokens`, in their order, with what the principal
    /// holds read once however many tokens are asked: its membership and role, the team's
    /// sign-in rule, and a key's scopes and restriction. A check that asks about several tokens
    /// at once (the deploy flow's `permissions`) makes one round of lookups instead of one per
    /// token, so a busy database is not multiplied into its budget. `authorize` is this with one
    /// token, so the two always agree.
    ///
    /// # Errors
    /// What `authorize` answers for every token alike, before any token is looked at, in the
    /// order it is checked:
    /// - `Forbidden` ("sign in required") when nobody is signed in, or the platform asks;
    /// - `NotFound` for a non-member (a deleted account too), and for a team session, a key or a
    ///   workflow run bound to another workspace;
    /// - `SecondFactorRequired` for a person without a second factor, in a team that requires
    ///   one, whatever they act through (a session, their key, a workflow they saved); service
    ///   accounts are exempt;
    /// - `SsoRequired` for a browser session without the team's required sign-in method, and
    ///   `Forbidden` for a key issued, or a workflow saved, before the team required it;
    /// - storage failures (`Upstream`).
    ///
    /// Otherwise each token's own answer is in the [`Answers`].
    pub async fn authorize_each(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        tokens: &[&str],
    ) -> Result<Answers, OneError> {
        let account = principal
            .account()
            .ok_or_else(|| OneError::forbidden("sign in required"))?;
        // Keys and team SSO sessions are bound to one workspace (spec 011 I4): any other is 404.
        if principal
            .bound_workspace()
            .is_some_and(|bound| bound != workspace)
        {
            return Err(OneError::not_found("workspace"));
        }
        let Some(granted) = self.permissions_of(workspace, account).await? else {
            return Err(OneError::not_found("workspace"));
        };
        self.check_sign_in_method(principal, workspace).await?;
        // A key's scopes and restriction are read once, when a token first gets that far.
        let mut key_scopes: Option<Vec<String>> = None;
        let mut restricted: Option<bool> = None;
        let mut out = Vec::with_capacity(tokens.len());
        for &permission in tokens {
            let refused = |why: String| Err(OneError::forbidden(why));
            if !granted.contains(permission) {
                out.push(refused(format!(
                    "your role does not include `{permission}`"
                )));
                continue;
            }
            if let Principal::ApiKey { key, .. } = principal {
                if key_scopes.is_none() {
                    key_scopes = Some(self.key_scopes(key).await?);
                }
                let scopes = key_scopes.as_deref().unwrap_or_default();
                if !scopes.is_empty() && !scopes.iter().any(|s| s == permission) {
                    out.push(refused(format!(
                        "this API key is not scoped for `{permission}`"
                    )));
                    continue;
                }
                if restricted.is_none() {
                    restricted = Some(!self.restrict_of(principal).await?.is_empty());
                }
                // Decision 15: a key restricted to some scopes acts in them only, never on the
                // whole workspace.
                if restricted == Some(true) {
                    out.push(refused(format!(
                        "this API key is restricted to some scopes; `{permission}` acts on the whole workspace"
                    )));
                    continue;
                }
            }
            if let Principal::Workflow { permissions, .. } = principal
                && !permissions.iter().any(|p| p == permission)
            {
                out.push(refused(format!(
                    "this workflow was saved by someone without `{permission}`"
                )));
                continue;
            }
            out.push(Ok(()));
        }
        Ok(Answers(out))
    }

    /// Everything `principal` may do in `workspace`, by the same rules as
    /// [`Authorizer::authorize`]: membership, the team's SSO requirement (R24), and an API key's
    /// workspace and scopes. For surfaces that filter by permission (search, presence) rather than
    /// asking about one. `Ok(None)` = not a member, or a key for another workspace.
    ///
    /// # Errors
    /// `Forbidden` when the team requires a sign-in method this session did not use; storage
    /// failures.
    pub async fn effective_permissions(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
    ) -> Result<Option<BTreeSet<String>>, OneError> {
        let Some(account) = principal.account() else {
            return Ok(None);
        };
        // Keys and team SSO sessions are bound to one workspace (spec 011 I4).
        if principal
            .bound_workspace()
            .is_some_and(|bound| bound != workspace)
        {
            return Ok(None);
        }
        let Some(mut granted) = self.permissions_of(workspace, account).await? else {
            return Ok(None);
        };
        self.check_sign_in_method(principal, workspace).await?;
        if let Principal::ApiKey { key, .. } = principal {
            // Long-lived surfaces (presence) re-ask: a key revoked since the request began is out.
            if !self.key_alive(key).await? {
                return Ok(None);
            }
            let scopes = self.key_scopes(key).await?;
            if !scopes.is_empty() {
                granted.retain(|p| scopes.contains(p));
            }
        }
        if let Principal::Workflow { permissions, .. } = principal {
            granted.retain(|p| permissions.contains(p));
        }
        Ok(Some(granted))
    }
}

/// What [`TenancyAuthorizer::authorize_each`] answers: one answer per token asked, in their order.
/// It allows nothing until it is read: [`Answers::all`] is `Ok` only when tokens were asked and
/// every one is allowed, and an `Answers` dropped unread is a warning, so
/// `authorize_each(…).await?;` is never taken for "every token allowed":
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// # use ever_one_core::OneError;
/// # use ever_one_tenancy::Answers;
/// # fn asked() -> Result<Answers, OneError> {
/// #     Ok(Answers::from(vec![Err(OneError::forbidden("not held"))]))
/// # }
/// # fn main() -> Result<(), OneError> {
/// asked()?; // refused when built: the answers are never read
/// # Ok(())
/// # }
/// ```
///
/// ```
/// #![deny(unused_must_use)]
/// # use ever_one_core::OneError;
/// # use ever_one_tenancy::Answers;
/// # fn asked() -> Result<Answers, OneError> {
/// #     Ok(Answers::from(vec![Ok(()), Ok(())]))
/// # }
/// # fn main() -> Result<(), OneError> {
/// asked()?.all()?; // read: every token asked is allowed
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
#[must_use = "an answer allows nothing until it is read: `all`, or each token's in order"]
pub struct Answers(Vec<Result<(), OneError>>);

impl Answers {
    /// `Ok` when at least one token was asked and every one is allowed.
    ///
    /// # Errors
    /// The first refusal, in the order the tokens were asked; `Forbidden` when no token was
    /// asked, since an empty list allows nothing.
    pub fn all(self) -> Result<(), OneError> {
        if self.0.is_empty() {
            return Err(OneError::forbidden("no permission was asked"));
        }
        self.0.into_iter().collect()
    }

    /// How many tokens were answered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether no token was answered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<Vec<Result<(), OneError>>> for Answers {
    fn from(answers: Vec<Result<(), OneError>>) -> Self {
        Self(answers)
    }
}

impl IntoIterator for Answers {
    type Item = Result<(), OneError>;
    type IntoIter = std::vec::IntoIter<Result<(), OneError>>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

/// What a workflow run's saved permissions narrow a decision to (spec 082 / H61), in the shape of
/// a key's scopes. A key with no scopes reaches everything its role does; a workflow saved with no
/// permission reaches nothing, so an empty list becomes one that matches no token.
fn workflow_scopes(permissions: &[String]) -> Vec<String> {
    if permissions.is_empty() {
        vec!["-:none".to_owned()]
    } else {
        permissions.to_vec()
    }
}

fn upstream(e: impl std::fmt::Display) -> OneError {
    OneError::Upstream {
        service: "postgres".into(),
        message: e.to_string(),
    }
}

impl TenancyAuthorizer {
    /// Recheck a key after a plugin waits for a database lock. For a shared
    /// pool use the caller's connection so queued writers cannot exhaust it.
    /// In isolated mode only the core pool has access to the key table.
    ///
    /// # Errors
    /// Refuses a stale, unscoped or non-personal key, or a failed database read.
    pub async fn recheck_key_scopes(
        &self,
        plugin_pool: &PgPool,
        connection: &mut sqlx::PgConnection,
        principal: &Principal,
        workspace: WorkspaceId,
        required: &[&str],
    ) -> ever_one_core::Result<()> {
        // Clones share the same pool's options object. Never infer identity
        // from the database address or matching settings across login roles.
        if std::ptr::eq(plugin_pool.options(), self.pool.options()) {
            Self::check_key(connection, principal, workspace, required).await
        } else {
            self.authorize_key_scopes(principal, workspace, required)
                .await
        }
    }

    async fn check_key(
        connection: &mut sqlx::PgConnection,
        principal: &Principal,
        workspace: WorkspaceId,
        required: &[&str],
    ) -> ever_one_core::Result<()> {
        let Principal::ApiKey {
            account,
            key,
            workspace: bound,
            ..
        } = principal
        else {
            return Err(OneError::forbidden("explicit API key scopes required"));
        };
        if *bound != workspace || required.is_empty() {
            return Err(OneError::forbidden("explicit API key scopes required"));
        }
        let live: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM one_api_keys
                WHERE id=$1 AND account_id=$2 AND workspace_id=$3 AND kind='personal'
                AND revoked_at IS NULL AND paused_at IS NULL
                AND (expires_at IS NULL OR expires_at > clock_timestamp())
                AND scopes @> $4::text[])",
        )
        .bind(key)
        .bind(account.to_string())
        .bind(workspace.to_string())
        .bind(required)
        .fetch_one(connection)
        .await
        .map_err(upstream)?;
        if !live {
            return Err(OneError::forbidden("explicit API key scopes required"));
        }
        Ok(())
    }
}

#[async_trait]
impl Authorizer for TenancyAuthorizer {
    async fn authorize_key_scopes(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        required: &[&str],
    ) -> ever_one_core::Result<()> {
        let mut connection = self.pool.acquire().await.map_err(upstream)?;
        Self::check_key(&mut connection, principal, workspace, required).await
    }

    async fn authorize_scoped(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        permission: &str,
        scope: &AccessScope,
    ) -> ever_one_core::Result<()> {
        let Some((role, held, scopes)) = self.holder(principal, workspace).await? else {
            return Err(OneError::not_found("workspace"));
        };
        match bindings::decide(
            &self.catalog,
            &bindings::Holder {
                role: &role,
                bindings: &held,
                key_scopes: &scopes,
            },
            permission,
            scope,
        ) {
            // Decision 15: a restricted key acts only inside its scopes.
            Decision::Allow if !bindings::within(&self.restrict_of(principal).await?, scope) => {
                Err(OneError::forbidden(format!(
                    "this API key is restricted to other scopes than {}",
                    scope.describe()
                )))
            }
            Decision::Allow => Ok(()),
            Decision::Forbidden(why) => Err(OneError::forbidden(why)),
            Decision::NotFound => Err(OneError::not_found(scope.describe())),
        }
    }

    async fn authorize_anywhere(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        permission: &str,
    ) -> ever_one_core::Result<()> {
        let Some((role, held, scopes)) = self.holder(principal, workspace).await? else {
            return Err(OneError::not_found("workspace"));
        };
        let holder = bindings::Holder {
            role: &role,
            bindings: &held,
            key_scopes: &scopes,
        };
        match bindings::anywhere(&self.catalog, &holder, permission) {
            Decision::Allow => {
                // Decision 15: a restricted key must reach something inside its scopes.
                let restrict = self.restrict_of(principal).await?;
                match bindings::restrict_filter(
                    bindings::reach(&self.catalog, &holder, permission),
                    &restrict,
                ) {
                    ScopeFilter::Only(reaches) if reaches.is_empty() => {
                        Err(OneError::not_found("workspace"))
                    }
                    _ => Ok(()),
                }
            }
            Decision::Forbidden(why) => Err(OneError::forbidden(why)),
            // As for a non-member: nothing of the plugin's is there for this principal.
            Decision::NotFound => Err(OneError::not_found("workspace")),
        }
    }

    async fn authorize(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        permission: &str,
    ) -> ever_one_core::Result<()> {
        // One token of `authorize_each`, so the two always agree.
        self.authorize_each(principal, workspace, &[permission])
            .await?
            .all()
    }
}

/// The workspace a principal is acting in: an API key's fixed workspace, or the session's active
/// one (falling back to the personal workspace, then the first membership).
///
/// # Errors
/// Storage failures; [`OneError::Forbidden`] for anonymous principals.
pub async fn active_workspace(
    pool: &PgPool,
    principal: &Principal,
) -> ever_one_core::Result<WorkspaceId> {
    match principal {
        Principal::ApiKey { workspace, .. } => Ok(*workspace),
        // A team SSO session never falls back to the personal workspace (spec 011 I4), and a
        // workflow run acts only in its workflow's workspace (spec 082 / H61).
        Principal::WorkspaceSession {
            account, workspace, ..
        }
        | Principal::Workflow {
            on_behalf_of: account,
            workspace,
            ..
        } => {
            let mut conn = pool.acquire().await.map_err(upstream)?;
            let member: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM one_memberships m
                                  JOIN one_workspaces w ON w.id = m.workspace_id
                                  JOIN one_accounts a ON a.id = m.account_id
                                 WHERE m.workspace_id = $1 AND m.account_id = $2
                                   AND w.deleted_at IS NULL AND a.deleted_at IS NULL)",
            )
            .bind(workspace.to_string())
            .bind(account.to_string())
            .fetch_one(&mut *conn)
            .await
            .map_err(upstream)?;
            member
                .then_some(*workspace)
                .ok_or_else(|| OneError::not_found("workspace"))
        }
        Principal::Account { account, session } => {
            let mut conn = pool.acquire().await.map_err(upstream)?;
            // A member's team, or one where a live support grant admits staff (decision 25).
            let row = sqlx::query(
                "SELECT s.active_workspace_id FROM one_sessions s
                 JOIN one_workspaces w ON w.id = s.active_workspace_id AND w.deleted_at IS NULL
                 WHERE s.id = $1
                   AND (EXISTS (SELECT 1 FROM one_memberships m
                                 WHERE m.workspace_id = s.active_workspace_id
                                   AND m.account_id = s.account_id)
                        OR EXISTS (SELECT 1 FROM one_support_grants g
                                    WHERE g.workspace_id = s.active_workspace_id
                                      AND g.staff_account_id = s.account_id
                                      AND g.status = 'approved' AND g.expires_at > now()))",
            )
            .bind(session.to_string())
            .fetch_optional(&mut *conn)
            .await
            .map_err(upstream)?;
            if let Some(row) = row {
                let id: String = row.try_get("active_workspace_id").map_err(upstream)?;
                if let Ok(id) = id.parse() {
                    return Ok(id);
                }
            }
            fallback_workspace(&mut conn, *account).await
        }
        Principal::Assistant { on_behalf_of, .. } => {
            let mut conn = pool.acquire().await.map_err(upstream)?;
            fallback_workspace(&mut conn, *on_behalf_of).await
        }
        _ => Err(OneError::forbidden("sign in required")),
    }
}

async fn fallback_workspace(
    conn: &mut sqlx::PgConnection,
    account: AccountId,
) -> ever_one_core::Result<WorkspaceId> {
    if let Some(personal) = workspaces::personal_of(conn, account)
        .await
        .map_err(OneError::from)?
    {
        return Ok(personal);
    }
    workspaces::list_for(conn, account)
        .await
        .map_err(OneError::from)?
        .first()
        .map(|w| w.id)
        .ok_or_else(|| OneError::not_found("no workspace"))
}

#[cfg(test)]
mod tests {
    use ever_one_core::OneError;

    use super::Answers;

    /// `all` allows only what was asked and held. An empty list allows nothing, and a refusal among
    /// allowed tokens is the answer, the first one in order.
    #[test]
    fn all_allows_only_tokens_asked_and_held() {
        assert!(Answers::from(vec![Ok(()), Ok(())]).all().is_ok());
        assert!(matches!(
            Answers::from(Vec::new()).all(),
            Err(OneError::Forbidden(_))
        ));
        let refused = Answers::from(vec![
            Ok(()),
            Err(OneError::forbidden("your role does not include `b`")),
            Err(OneError::not_found("workspace")),
        ])
        .all();
        assert!(
            matches!(&refused, Err(OneError::Forbidden(why)) if why.contains("`b`")),
            "{refused:?}"
        );
    }
}
