//! The action registry: one typed, permission-checked operation per thing a person can do.
//!
//! Every surface that is not a hand-built page reaches the platform through actions — the
//! assistant's tools, `GET/POST /v1/actions`, the MCP server and the operator CLI. An action
//! declares its input as JSON Schema, the permissions it needs, and whether it is
//! destructive (the assistant then asks the person to confirm before it runs).
//!
//! [`invoke`] is the only way to run one: it authorises `permission` for the principal **in the
//! workspace the call names** before `run` sees the input, so an action body never has to repeat
//! the check, and an assistant acting on someone's behalf can never exceed that person's role.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::{AccessScope, Authorizer, OneError, Principal, WorkspaceId};
use serde::Serialize;

/// Who is acting, and where.
#[derive(Debug, Clone)]
pub struct ActionContext {
    /// The principal (a person, their API key, or the assistant on their behalf).
    pub principal: Principal,
    /// The workspace the action runs in.
    pub workspace: WorkspaceId,
}

/// How an action's permission is checked (spec 044 / H23 decision 9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scoping {
    /// In the workspace, by the principal's role (every action before H23, and every action of a
    /// plugin that is not a hosting one).
    Workspace,
    /// On the one object the input names ([`Action::object_scope`]): the role, then the role
    /// bindings that reach the object.
    Object,
    /// A list: the permission held anywhere in the workspace, and the action returns only what the
    /// principal reaches (`TenancyAuthorizer::visible`).
    Filtered,
}

/// One operation.
#[async_trait]
pub trait Action: Send + Sync {
    /// Stable, dotted, plugin-prefixed name: `teams.invite`, `projects.create`.
    fn name(&self) -> &'static str;

    /// One line a person (or a model) reads to decide whether this is the right action.
    fn description(&self) -> &'static str;

    /// JSON Schema of the input object.
    fn input_schema(&self) -> serde_json::Value;

    /// The permission token checked in the context's workspace before [`Action::run`].
    fn permission(&self) -> &'static str;

    /// Also required, on the very same object or workspace as the primary token.
    fn additional_permissions(&self) -> &'static [&'static str] {
        &[]
    }

    /// Require an API key to name all permissions explicitly. Empty scopes cannot
    /// inherit a role for such an action. Session access is a separate decision.
    fn explicit_key_scopes(&self) -> bool {
        false
    }

    /// Surface-independent principal restriction, also applied on direct calls.
    fn allows_principal(&self, _principal: &Principal) -> bool {
        true
    }

    /// Destructive actions need an explicit confirmation from the person before an assistant
    /// runs them (deleting, removing someone, revoking).
    fn destructive(&self) -> bool {
        false
    }

    /// Whether this action may be offered or invoked as an MCP tool. Enforce
    /// interactive review boundaries even if a tool client holds a browser session.
    /// This can only narrow access. Normal permission checks still apply.
    fn allows_mcp(&self, _principal: &Principal) -> bool {
        true
    }

    /// The action only reads: it changes nothing, on the platform or anywhere else (MCP's
    /// `readOnlyHint`). By default, an action that needs a `…:read` permission and is not
    /// destructive (an action that may stop something is never read-only, whatever permission it
    /// is checked with); an action that needs a stronger permission and still only reads (a plan
    /// shown before a change) says so.
    fn read_only(&self) -> bool {
        self.permission().ends_with(":read") && !self.destructive()
    }

    /// The values this action's answer shows once, as JSON pointers into the answer (a hook's
    /// signing secret, a deploy hook's token, a URL that carries a token): the platform issues them
    /// and never shows them again. A surface that keeps answers and hands them to a model cannot
    /// show such a value to the person, so it does not offer the action (the assistant, until a
    /// conversation can show the value once); where an answer still reaches it, it keeps
    /// [`SHOWN_ONCE`] in their place, through [`hide_shown_once`]. Default: none.
    fn shown_once(&self) -> &'static [&'static str] {
        &[]
    }

    /// How [`Action::permission`] is checked. Default: [`Scoping::Workspace`].
    fn scoping(&self) -> Scoping {
        Scoping::Workspace
    }

    /// The object a [`Scoping::Object`] action acts on, read from its input in the context's
    /// workspace (and only there). Asked after the permission is known to be held somewhere, so
    /// nothing is looked up for a principal who can act nowhere.
    ///
    /// # Errors
    /// [`OneError::NotFound`] when the input names no such object; [`OneError::Invalid`] when it
    /// names none.
    async fn object_scope(
        &self,
        cx: &ActionContext,
        input: &serde_json::Value,
    ) -> Result<AccessScope, OneError> {
        let _ = (cx, input);
        Err(OneError::internal(format!(
            "`{}` is scoped to an object but does not name it",
            self.name()
        )))
    }

    /// Runs the action. The permission has already been checked.
    ///
    /// # Errors
    /// Whatever the operation refuses with — [`OneError::Invalid`] for bad input, etc.
    async fn run(
        &self,
        cx: &ActionContext,
        input: serde_json::Value,
    ) -> Result<serde_json::Value, OneError>;
}

/// What a listing shows about an action.
#[derive(Debug, Clone, Serialize)]
pub struct ActionInfo {
    /// Name.
    pub name: &'static str,
    /// Description.
    pub description: &'static str,
    /// Input schema.
    pub input_schema: serde_json::Value,
    /// Required permission.
    pub permission: &'static str,
    /// Additional required tokens. Omitted on existing single-permission actions.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub additional_permissions: Vec<&'static str>,
    /// An API key must explicitly list the required tokens.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub explicit_key_scopes: bool,
    /// Needs confirmation.
    pub destructive: bool,
}

impl ActionInfo {
    /// The listing view of an action.
    #[must_use]
    pub fn of(action: &dyn Action) -> Self {
        Self {
            name: action.name(),
            description: action.description(),
            input_schema: action.input_schema(),
            permission: action.permission(),
            additional_permissions: action.additional_permissions().to_vec(),
            explicit_key_scopes: action.explicit_key_scopes(),
            destructive: action.destructive(),
        }
    }
}

/// What a value an action shows once ([`Action::shown_once`]) is kept as. It says only what is
/// true: the value was issued and is not kept here. Nothing shows such a value again: through the
/// assistant the person sees it once, in the answer to their confirmation (spec 081).
pub const SHOWN_ONCE: &str = "[issued, not kept here]";

/// `answer` with each value `action` shows once replaced by [`SHOWN_ONCE`]; how many were. A
/// pointer the answer does not hold, or holds as `null`, is left as it is.
pub fn hide_shown_once(action: &dyn Action, answer: &mut serde_json::Value) -> usize {
    take_shown_once(action, answer).len()
}

/// The values `action` shows once, taken out of `answer` by their pointers: each is replaced by
/// [`SHOWN_ONCE`] there, so what is left is the answer as it may be kept and sent on. The values go
/// to the one place that shows them (the assistant's confirmation answer, spec 081). A pointer the
/// answer does not hold, or holds as `null`, is left out.
pub fn take_shown_once(
    action: &dyn Action,
    answer: &mut serde_json::Value,
) -> serde_json::Map<String, serde_json::Value> {
    let mut taken = serde_json::Map::new();
    for pointer in action.shown_once() {
        if let Some(value) = answer.pointer_mut(pointer).filter(|v| !v.is_null()) {
            let value = std::mem::replace(value, serde_json::Value::String(SHOWN_ONCE.to_owned()));
            taken.insert((*pointer).to_owned(), value);
        }
    }
    taken
}

/// Every installed action. Shared as a resource; the composition root fills it from each
/// plugin's [`crate::Plugin::actions`] once the plugins have started.
#[derive(Clone, Default)]
pub struct ActionRegistry {
    inner: Arc<RwLock<Vec<Arc<dyn Action>>>>,
}

impl std::fmt::Debug for ActionRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActionRegistry")
            .field("actions", &self.names())
            .finish()
    }
}

impl ActionRegistry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds actions (a later action with the same name replaces the earlier one).
    pub fn register(&self, actions: impl IntoIterator<Item = Arc<dyn Action>>) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        for action in actions {
            list.retain(|a| a.name() != action.name());
            list.push(action);
        }
        list.sort_by_key(|a| a.name());
    }

    /// One action by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn Action>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|a| a.name() == name)
            .cloned()
    }

    /// Every action, sorted by name.
    #[must_use]
    pub fn all(&self) -> Vec<Arc<dyn Action>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Every action name.
    #[must_use]
    pub fn names(&self) -> Vec<&'static str> {
        self.all().iter().map(|a| a.name()).collect()
    }

    /// The actions whose permission is in `granted` — what a person (or their assistant) may use.
    #[must_use]
    pub fn permitted(&self, granted: &dyn Fn(&str) -> bool) -> Vec<Arc<dyn Action>> {
        self.all()
            .into_iter()
            .filter(|a| permissions(a.as_ref()).all(granted))
            .collect()
    }

    /// Filter discovery using the same actor restriction and key semantics as
    /// invocation. The caller supplies raw key scopes in addition to role grants.
    #[must_use]
    fn permitted_for(
        &self,
        principal: &Principal,
        granted: &dyn Fn(&str) -> bool,
        scopes: Option<&[String]>,
    ) -> Vec<Arc<dyn Action>> {
        self.permitted(granted)
            .into_iter()
            .filter(|a| a.allows_principal(principal))
            .filter(|a| {
                !matches!(principal, Principal::ApiKey { .. })
                    || match scopes {
                        None | Some([]) => !a.explicit_key_scopes(),
                        Some(literal) => {
                            permissions(a.as_ref()).all(|p| literal.iter().any(|token| token == p))
                        }
                    }
            })
            .collect()
    }

    /// Discover actions using the caller's grants anywhere and their raw key scopes.
    /// For protected workspace actions, two unrelated project grants cannot
    /// substitute for the workspace role. Check each distinct policy once per
    /// listing. Invocation always checks again.
    ///
    /// # Errors
    /// Propagates an authorization service failure. Ordinary denials omit the action.
    pub async fn discover(
        &self,
        authorizer: &dyn Authorizer,
        cx: &ActionContext,
        granted: &BTreeSet<String>,
        scopes: Option<&[String]>,
    ) -> Result<Vec<Arc<dyn Action>>, OneError> {
        let mut decisions = BTreeMap::new();
        let mut visible = Vec::new();
        for action in self.permitted_for(&cx.principal, &|p| granted.contains(p), scopes) {
            if action.scoping() == Scoping::Filtered && !action.additional_permissions().is_empty()
            {
                continue;
            }
            if action.scoping() == Scoping::Workspace
                && (action.explicit_key_scopes() || !action.additional_permissions().is_empty())
            {
                let policy = (
                    action.explicit_key_scopes(),
                    permissions(action.as_ref()).collect::<Vec<_>>(),
                );
                let allowed = if let Some(&known) = decisions.get(&policy) {
                    known
                } else {
                    let allowed =
                        match authorize(authorizer, action.as_ref(), cx, &serde_json::Value::Null)
                            .await
                        {
                            Ok(_) => true,
                            Err(OneError::Forbidden(_) | OneError::NotFound(_)) => false,
                            Err(error) => return Err(error),
                        };
                    decisions.insert(policy, allowed);
                    allowed
                };
                if !allowed {
                    continue;
                }
            }
            visible.push(action);
        }
        Ok(visible)
    }
}

fn permissions(action: &dyn Action) -> impl Iterator<Item = &'static str> {
    std::iter::once(action.permission()).chain(action.additional_permissions().iter().copied())
}

/// Authorises, validates and runs one action. The input is checked against the action's declared
/// schema (R13) before the action sees it; a missing input is an empty object.
///
/// # Errors
/// [`OneError::NotFound`] for an unknown action (or a workspace the principal is not in),
/// [`OneError::Forbidden`] without the permission, [`OneError::Invalid`] for input the schema
/// refuses, then whatever the action returns.
pub async fn invoke(
    registry: &ActionRegistry,
    authorizer: &dyn Authorizer,
    cx: &ActionContext,
    name: &str,
    input: serde_json::Value,
) -> Result<serde_json::Value, OneError> {
    let action = registry
        .get(name)
        .ok_or_else(|| OneError::not_found(format!("action `{name}`")))?;
    let input = if input.is_null() {
        serde_json::json!({})
    } else {
        input
    };
    let scope = authorize(authorizer, action.as_ref(), cx, &input).await?;
    crate::schema::validate(&action.input_schema(), &input)
        .map_err(|why| OneError::invalid(format!("invalid-input: {why}")))?;
    on_object(scope, action.run(cx, input)).await
}

tokio::task_local! {
    /// The object the running action acts on (spec 044 / H23).
    static ACTING_ON: AccessScope;
}

/// The object the running action acts on, when it is checked on one ([`Scoping::Object`]): what the
/// audit log records as the change's scope (spec 044 / H23). `None` outside such an action.
#[must_use]
pub fn acting_on() -> Option<AccessScope> {
    ACTING_ON.try_with(Clone::clone).ok()
}

/// Runs `run` (an action's body) with `scope` as the object it acts on, so whatever it audits
/// carries that scope ([`acting_on`]). Every surface that runs an action runs it through here.
pub async fn on_object<F: std::future::Future>(scope: Option<AccessScope>, run: F) -> F::Output {
    match scope {
        Some(scope) => ACTING_ON.scope(scope, run).await,
        None => run.await,
    }
}

/// Checks `action`'s permission for `cx` (spec 044 / H23 decision 9), as its [`Action::scoping`]
/// says: in the workspace; on the object (first held anywhere, then on the object
/// [`Action::object_scope`] names); or, for a list, anywhere. Every surface that runs an action
/// checks through here.
///
/// Answers the object's scope for an action checked on one, which the caller runs the action
/// with ([`on_object`]).
///
/// # Errors
/// [`OneError::NotFound`] outside everything the principal can read (or a workspace it is not
/// in), [`OneError::Forbidden`] without the permission, then the object's lookup errors.
pub async fn authorize(
    authorizer: &dyn Authorizer,
    action: &dyn Action,
    cx: &ActionContext,
    input: &serde_json::Value,
) -> Result<Option<AccessScope>, OneError> {
    if !action.allows_principal(&cx.principal) {
        return Err(OneError::forbidden("action unavailable to this principal"));
    }
    if action.explicit_key_scopes() && matches!(cx.principal, Principal::ApiKey { .. }) {
        authorizer
            .authorize_key_scopes(
                &cx.principal,
                cx.workspace,
                &permissions(action).collect::<Vec<_>>(),
            )
            .await?;
    }
    match action.scoping() {
        Scoping::Workspace => {
            for permission in permissions(action) {
                authorizer
                    .authorize(&cx.principal, cx.workspace, permission)
                    .await?;
            }
            Ok(None)
        }
        Scoping::Filtered => {
            // A filtered list currently narrows its result with one permission.
            // Two grants held somewhere need not overlap on any one row.
            if !action.additional_permissions().is_empty() {
                return Err(OneError::forbidden(
                    "multiple permissions require a common scope",
                ));
            }
            authorizer
                .authorize_anywhere(&cx.principal, cx.workspace, action.permission())
                .await?;
            Ok(None)
        }
        Scoping::Object => {
            for permission in permissions(action) {
                authorizer
                    .authorize_anywhere(&cx.principal, cx.workspace, permission)
                    .await?;
            }
            // The lookup reads the input: refuse a malformed one as every action does, first.
            crate::schema::validate(&action.input_schema(), input)
                .map_err(|why| OneError::invalid(format!("invalid-input: {why}")))?;
            let scope = action.object_scope(cx, input).await?;
            for permission in permissions(action) {
                authorizer
                    .authorize_scoped(&cx.principal, cx.workspace, permission, &scope)
                    .await?;
            }
            Ok(Some(scope))
        }
    }
}

/// Reads a required string field from an action's input.
///
/// # Errors
/// [`OneError::Invalid`] naming the field.
pub fn required_str<'a>(input: &'a serde_json::Value, field: &str) -> Result<&'a str, OneError> {
    input
        .get(field)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| OneError::invalid(format!("`{field}` is required")))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use ever_one_core::{AccountId, Authorizer, OneError, Principal, WorkspaceId};
    use serde_json::{Value, json};

    use super::{
        Action, ActionContext, ActionRegistry, SHOWN_ONCE, hide_shown_once, invoke, required_str,
        take_shown_once,
    };

    struct Echo;

    #[async_trait]
    impl Action for Echo {
        fn name(&self) -> &'static str {
            "test.echo"
        }
        fn description(&self) -> &'static str {
            "Echoes its input."
        }
        fn input_schema(&self) -> Value {
            json!({ "type": "object" })
        }
        fn permission(&self) -> &'static str {
            "test:read"
        }
        async fn run(&self, _cx: &ActionContext, input: Value) -> Result<Value, OneError> {
            Ok(input)
        }
    }

    struct Only(&'static str);

    #[async_trait]
    impl Authorizer for Only {
        async fn authorize(
            &self,
            _principal: &Principal,
            _workspace: WorkspaceId,
            permission: &str,
        ) -> ever_one_core::Result<()> {
            if permission == self.0 {
                Ok(())
            } else {
                Err(OneError::forbidden("no"))
            }
        }
    }

    fn cx() -> ActionContext {
        ActionContext {
            principal: Principal::Assistant {
                on_behalf_of: AccountId::new(),
                team_sso: false,
            },
            workspace: WorkspaceId::new(),
        }
    }

    #[tokio::test]
    async fn invoke_checks_the_permission_first() {
        let registry = ActionRegistry::new();
        registry.register([Arc::new(Echo) as Arc<dyn Action>]);
        let ok = invoke(
            &registry,
            &Only("test:read"),
            &cx(),
            "test.echo",
            json!({"a": 1}),
        )
        .await
        .unwrap();
        assert_eq!(ok, json!({"a": 1}));
        let refused = invoke(&registry, &Only("other"), &cx(), "test.echo", json!({})).await;
        assert!(matches!(refused, Err(OneError::Forbidden(_))));
        let missing = invoke(&registry, &Only("test:read"), &cx(), "nope", json!({})).await;
        assert!(matches!(missing, Err(OneError::NotFound(_))));
    }

    /// An action on one object, which records whether its object was looked up.
    struct OnObject(std::sync::atomic::AtomicBool);

    #[async_trait]
    impl Action for OnObject {
        fn name(&self) -> &'static str {
            "test.object"
        }
        fn description(&self) -> &'static str {
            "Acts on one object."
        }
        fn input_schema(&self) -> Value {
            json!({ "type": "object" })
        }
        fn permission(&self) -> &'static str {
            "test:write"
        }
        fn scoping(&self) -> super::Scoping {
            super::Scoping::Object
        }
        async fn object_scope(
            &self,
            _cx: &ActionContext,
            input: &Value,
        ) -> Result<ever_one_core::AccessScope, OneError> {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(ever_one_core::AccessScope::project(required_str(
                input, "project",
            )?))
        }
        /// Answers the object it ran on, as the audit log reads it.
        async fn run(&self, _cx: &ActionContext, _input: Value) -> Result<Value, OneError> {
            Ok(json!({ "on": super::acting_on().and_then(|s| s.project) }))
        }
    }

    /// Holds `test:write` somewhere, and on project `prj_mine` only.
    struct Bound {
        anywhere: bool,
    }

    #[async_trait]
    impl Authorizer for Bound {
        async fn authorize(
            &self,
            _principal: &Principal,
            _workspace: WorkspaceId,
            _permission: &str,
        ) -> ever_one_core::Result<()> {
            Err(OneError::forbidden("not in the workspace"))
        }
        async fn authorize_anywhere(
            &self,
            _principal: &Principal,
            _workspace: WorkspaceId,
            _permission: &str,
        ) -> ever_one_core::Result<()> {
            if self.anywhere {
                Ok(())
            } else {
                Err(OneError::not_found("workspace"))
            }
        }
        async fn authorize_scoped(
            &self,
            _principal: &Principal,
            _workspace: WorkspaceId,
            _permission: &str,
            scope: &ever_one_core::AccessScope,
        ) -> ever_one_core::Result<()> {
            if scope.project.as_deref() == Some("prj_mine") {
                Ok(())
            } else {
                Err(OneError::not_found("project"))
            }
        }
    }

    /// Spec 044 / H23: an action on one object is checked on that object, and only once the
    /// permission is held somewhere, so nothing is looked up for a principal who can act nowhere.
    #[tokio::test]
    async fn an_object_action_is_checked_on_its_object_after_anywhere() {
        let action = Arc::new(OnObject(std::sync::atomic::AtomicBool::new(false)));
        let registry = ActionRegistry::new();
        registry.register([action.clone() as Arc<dyn Action>]);
        let run = |anywhere: bool, project: &'static str| {
            let registry = registry.clone();
            async move {
                invoke(
                    &registry,
                    &Bound { anywhere },
                    &cx(),
                    "test.object",
                    json!({ "project": project }),
                )
                .await
            }
        };
        // The action runs knowing its object; outside an action there is none.
        assert_eq!(
            run(true, "prj_mine").await.unwrap(),
            json!({ "on": "prj_mine" })
        );
        assert!(super::acting_on().is_none());
        assert!(matches!(
            run(true, "prj_other").await,
            Err(OneError::NotFound(_))
        ));
        action.0.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            run(false, "prj_mine").await,
            Err(OneError::NotFound(_))
        ));
        assert!(
            !action.0.load(std::sync::atomic::Ordering::SeqCst),
            "no lookup for a principal who can act nowhere"
        );
    }

    #[test]
    fn permitted_filters_by_grant() {
        let registry = ActionRegistry::new();
        registry.register([Arc::new(Echo) as Arc<dyn Action>]);
        assert_eq!(registry.permitted(&|p| p == "test:read").len(), 1);
        assert!(registry.permitted(&|_| false).is_empty());
    }

    struct Reserve(super::Scoping);

    #[async_trait]
    impl Action for Reserve {
        fn name(&self) -> &'static str {
            "test.reserve"
        }
        fn description(&self) -> &'static str {
            "Check both permissions."
        }
        fn input_schema(&self) -> Value {
            json!({"type":"object"})
        }
        fn permission(&self) -> &'static str {
            "test:spend"
        }
        fn additional_permissions(&self) -> &'static [&'static str] {
            &["test:manage"]
        }
        fn explicit_key_scopes(&self) -> bool {
            true
        }
        fn scoping(&self) -> super::Scoping {
            self.0
        }
        async fn object_scope(
            &self,
            _cx: &ActionContext,
            input: &Value,
        ) -> Result<ever_one_core::AccessScope, OneError> {
            Ok(ever_one_core::AccessScope::project(required_str(
                input, "project",
            )?))
        }
        async fn run(&self, _cx: &ActionContext, _input: Value) -> Result<Value, OneError> {
            Ok(json!(true))
        }
    }

    #[tokio::test]
    async fn discovery_requires_both_grants_and_literal_key_scopes() {
        let registry = ActionRegistry::new();
        let action = Reserve(super::Scoping::Workspace);
        let info = serde_json::to_value(super::ActionInfo::of(&action)).unwrap();
        assert_eq!(info["permission"], "test:spend");
        assert_eq!(info["additional_permissions"], json!(["test:manage"]));
        assert_eq!(info["explicit_key_scopes"], true);
        let legacy = serde_json::to_value(super::ActionInfo::of(&Echo)).unwrap();
        assert!(legacy.get("additional_permissions").is_none());
        assert!(legacy.get("explicit_key_scopes").is_none());
        registry.register([Arc::new(action) as Arc<dyn Action>]);
        let key = Principal::ApiKey {
            account: AccountId::new(),
            workspace: WorkspaceId::new(),
            key: "test".into(),
            team_sso: false,
        };
        assert!(registry.permitted(&|p| p == "test:spend").is_empty());
        assert!(registry.permitted_for(&key, &|_| true, None).is_empty());
        let scopes = ["test:spend".to_owned(), "test:manage".to_owned()];
        let granted = scopes.clone().into_iter().collect();
        let projects = Bound { anywhere: true };
        assert!(
            registry
                .discover(&projects, &cx(), &granted, None)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            registry
                .discover(&Split, &cx(), &granted, None)
                .await
                .unwrap()
                .len(),
            1
        );
        let key_cx = ActionContext {
            principal: key.clone(),
            ..cx()
        };
        assert!(
            registry
                .discover(&Split, &key_cx, &granted, Some(&scopes))
                .await
                .unwrap()
                .is_empty()
        );
        for n in 0..=2 {
            let shown = registry.permitted_for(&key, &|_| true, Some(&scopes[..n]));
            assert_eq!(shown.len(), usize::from(n == 2));
        }
        assert_eq!(
            registry
                .permitted_for(&cx().principal, &|_| true, None)
                .len(),
            1
        );
    }

    struct Split;

    #[async_trait]
    impl Authorizer for Split {
        async fn authorize(
            &self,
            _: &Principal,
            _: WorkspaceId,
            _: &str,
        ) -> ever_one_core::Result<()> {
            Ok(())
        }
        async fn authorize_scoped(
            &self,
            _: &Principal,
            _: WorkspaceId,
            token: &str,
            object: &ever_one_core::AccessScope,
        ) -> ever_one_core::Result<()> {
            match (object.project.as_deref(), token) {
                (Some("both"), _) | (Some("a"), "test:spend") | (Some("b"), "test:manage") => {
                    Ok(())
                }
                _ => Err(OneError::forbidden("wrong object")),
            }
        }
    }

    #[tokio::test]
    async fn one_invocation_cannot_combine_different_objects_or_inherit_key_scopes() {
        let cx = cx();
        let target = Reserve(super::Scoping::Object);
        for project in ["a", "b", "both"] {
            let got = super::authorize(&Split, &target, &cx, &json!({"project":project})).await;
            assert_eq!(got.is_ok(), project == "both");
        }
        let op = Reserve(super::Scoping::Workspace);
        assert!(
            super::authorize(&Only("test:spend"), &op, &cx, &json!({}))
                .await
                .is_err()
        );
        assert!(super::authorize(&Split, &op, &cx, &json!({})).await.is_ok());
        let key = ActionContext {
            workspace: cx.workspace,
            principal: Principal::ApiKey {
                account: AccountId::new(),
                workspace: cx.workspace,
                key: "sample".to_owned(),
                team_sso: false,
            },
        };
        assert!(
            super::authorize(&Split, &op, &key, &json!({}))
                .await
                .is_err()
        );
        let list = Reserve(super::Scoping::Filtered);
        assert!(
            super::authorize(&Split, &list, &cx, &json!({}))
                .await
                .is_err()
        );
    }

    #[test]
    fn required_strings_are_trimmed_and_named() {
        assert_eq!(required_str(&json!({"name": " x "}), "name").unwrap(), "x");
        let err = required_str(&json!({}), "name").unwrap_err();
        assert!(err.to_string().contains("name"));
    }

    /// Issues a hook: its token and its nested secret are shown once.
    struct Issues;

    #[async_trait]
    impl Action for Issues {
        fn name(&self) -> &'static str {
            "test.issue"
        }
        fn description(&self) -> &'static str {
            "Issues a hook; its token is shown once."
        }
        fn input_schema(&self) -> Value {
            json!({ "type": "object" })
        }
        fn permission(&self) -> &'static str {
            "test:write"
        }
        fn shown_once(&self) -> &'static [&'static str] {
            &["/token", "/signing/secret", "/absent", "/later"]
        }
        async fn run(&self, _cx: &ActionContext, input: Value) -> Result<Value, OneError> {
            Ok(input)
        }
    }

    /// The values an action declares shown once are replaced in a kept answer, wherever they sit; a
    /// pointer the answer lacks or holds as `null` changes nothing. Control: the rest of the answer
    /// is kept, and an action that declares none keeps its answer whole.
    #[test]
    fn values_shown_once_are_replaced_in_a_kept_answer() {
        let issued = json!({ "id": "hk_1", "token": "tok-SENTINEL", "later": null,
                             "signing": { "secret": "sec-SENTINEL", "alg": "hmac-sha256" } });
        let mut kept = issued.clone();
        assert_eq!(hide_shown_once(&Issues, &mut kept), 2);
        assert_eq!(
            kept,
            json!({ "id": "hk_1", "token": SHOWN_ONCE, "later": null,
                    "signing": { "secret": SHOWN_ONCE, "alg": "hmac-sha256" } })
        );
        let mut echoed = issued.clone();
        assert_eq!(hide_shown_once(&Echo, &mut echoed), 0);
        assert_eq!(echoed, issued);
    }

    /// Spec 081: the values an action shows once are taken out of its answer by their pointers, for
    /// the one answer that shows them to the person, and the answer left behind is the kept one.
    /// Control: an action that declares none gives nothing and keeps its answer.
    #[test]
    fn values_shown_once_are_taken_out_by_their_pointers() {
        let issued = json!({ "id": "hk_1", "token": "tok-SENTINEL", "later": null,
                             "signing": { "secret": "sec-SENTINEL", "alg": "hmac-sha256" } });
        let mut left = issued.clone();
        let taken = take_shown_once(&Issues, &mut left);
        assert_eq!(
            Value::Object(taken),
            json!({ "/token": "tok-SENTINEL", "/signing/secret": "sec-SENTINEL" })
        );
        let mut kept = issued.clone();
        hide_shown_once(&Issues, &mut kept);
        assert_eq!(left, kept);
        let mut echoed = issued.clone();
        assert!(take_shown_once(&Echo, &mut echoed).is_empty());
        assert_eq!(echoed, issued);
    }
}
