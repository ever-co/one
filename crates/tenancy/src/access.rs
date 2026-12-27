//! The one-call permission check plugins use in handlers.
//!
//! ```text
//! let access = Access::require(&pool, authorizer.as_ref(), &principal, "projects:read").await?;
//! // access.account, access.workspace are now trustworthy
//! ```

use ever_one_core::{AccessScope, AccountId, Authorizer, OneError, Principal, WorkspaceId};
use ever_one_db::PgPool;

/// A principal that has been authorised for a permission in its active workspace.
#[derive(Debug, Clone)]
pub struct Access {
    /// Who.
    pub principal: Principal,
    /// The account that answers.
    pub account: AccountId,
    /// The workspace acted in.
    pub workspace: WorkspaceId,
    /// The object checked, when the check was on one (spec 044 / H23): what the action runs with
    /// (`ever_one_plugin_api::actions::on_object`), so its audit rows carry the scope.
    pub scope: Option<AccessScope>,
}

impl Access {
    /// Resolves the active workspace and checks `permission` there.
    ///
    /// # Errors
    /// [`OneError::Forbidden`] (anonymous or missing permission), [`OneError::NotFound`]
    /// (not a member), storage failures.
    pub async fn require(
        pool: &PgPool,
        authorizer: &dyn Authorizer,
        principal: &Principal,
        permission: &str,
    ) -> Result<Self, OneError> {
        let account = principal
            .account()
            .ok_or_else(|| OneError::forbidden("sign in required"))?;
        let workspace = crate::active_workspace(pool, principal).await?;
        authorizer
            .authorize(principal, workspace, permission)
            .await?;
        Ok(Self {
            principal: principal.clone(),
            account,
            workspace,
            scope: None,
        })
    }

    /// Resolves the active workspace and checks `permission` on the object at `scope` (spec 044 /
    /// H23 decision 9): the workspace role, then the role bindings that reach the object. Outside
    /// everything the principal can read the answer is not found.
    ///
    /// # Errors
    /// As [`Access::require`].
    pub async fn require_scoped(
        pool: &PgPool,
        authorizer: &dyn Authorizer,
        principal: &Principal,
        permission: &str,
        scope: &AccessScope,
    ) -> Result<Self, OneError> {
        let account = principal
            .account()
            .ok_or_else(|| OneError::forbidden("sign in required"))?;
        let workspace = crate::active_workspace(pool, principal).await?;
        authorizer
            .authorize_scoped(principal, workspace, permission, scope)
            .await?;
        Ok(Self {
            principal: principal.clone(),
            account,
            workspace,
            scope: None,
        })
    }

    /// Resolves the active workspace and checks `action`'s permission there as the action's
    /// [`Scoping`](ever_one_plugin_api::Scoping) says (spec 044 / H23): what a plugin's REST
    /// route does before it runs one of its actions, as `invoke` does for every other surface.
    ///
    /// # Errors
    /// As [`Access::require_scoped`], plus the object's lookup errors.
    pub async fn for_action(
        pool: &PgPool,
        authorizer: &dyn Authorizer,
        principal: &Principal,
        action: &dyn ever_one_plugin_api::Action,
        input: &serde_json::Value,
    ) -> Result<Self, OneError> {
        let account = principal
            .account()
            .ok_or_else(|| OneError::forbidden("sign in required"))?;
        let workspace = crate::active_workspace(pool, principal).await?;
        let cx = ever_one_plugin_api::ActionContext {
            principal: principal.clone(),
            workspace,
        };
        let scope = ever_one_plugin_api::actions::authorize(authorizer, action, &cx, input).await?;
        Ok(Self {
            principal: principal.clone(),
            account,
            workspace,
            scope,
        })
    }

    /// Resolves the active workspace and checks that `permission` is held somewhere in it, by the
    /// role or by a role binding (spec 044 / H23 decision 9): what a list route asks before it
    /// reads rows, which it then filters with `TenancyAuthorizer::visible`.
    ///
    /// # Errors
    /// [`OneError::NotFound`] when nothing of the permission's plugin is visible (as for a
    /// non-member), [`OneError::Forbidden`] without the permission, storage failures.
    pub async fn require_anywhere(
        pool: &PgPool,
        authorizer: &dyn Authorizer,
        principal: &Principal,
        permission: &str,
    ) -> Result<Self, OneError> {
        let account = principal
            .account()
            .ok_or_else(|| OneError::forbidden("sign in required"))?;
        let workspace = crate::active_workspace(pool, principal).await?;
        authorizer
            .authorize_anywhere(principal, workspace, permission)
            .await?;
        Ok(Self {
            principal: principal.clone(),
            account,
            workspace,
            scope: None,
        })
    }

    /// What a route on one object checks (spec 044 / H23 decisions 9 and 12): `permission` held
    /// somewhere (so nothing is looked up for a principal who can act nowhere, and no id leaks),
    /// then on the object, whose scope `scope` reads in the workspace it is given.
    ///
    /// # Errors
    /// As [`Access::require_anywhere`], then the lookup's errors, then the scoped check's.
    pub async fn require_on<F, Fut>(
        pool: &PgPool,
        authorizer: &dyn Authorizer,
        principal: &Principal,
        permission: &str,
        scope: F,
    ) -> Result<Self, OneError>
    where
        F: FnOnce(WorkspaceId) -> Fut + Send,
        Fut: std::future::Future<Output = Result<AccessScope, OneError>> + Send,
    {
        let access = Self::require_anywhere(pool, authorizer, principal, permission).await?;
        let scope = scope(access.workspace).await?;
        authorizer
            .authorize_scoped(principal, access.workspace, permission, &scope)
            .await?;
        Ok(access)
    }

    /// Checks `permission` in an explicitly named workspace (routes that carry a workspace id).
    ///
    /// # Errors
    /// As [`Access::require`].
    pub async fn require_in(
        authorizer: &dyn Authorizer,
        principal: &Principal,
        workspace: WorkspaceId,
        permission: &str,
    ) -> Result<Self, OneError> {
        let account = principal
            .account()
            .ok_or_else(|| OneError::forbidden("sign in required"))?;
        authorizer
            .authorize(principal, workspace, permission)
            .await?;
        Ok(Self {
            principal: principal.clone(),
            account,
            workspace,
            scope: None,
        })
    }
}
