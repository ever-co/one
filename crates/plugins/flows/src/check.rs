//! Saving a document: what the validator checks it against (the registered kinds, the saver's
//! permissions) and what a kind's own check may read (read actions, as the saver).

use std::collections::BTreeSet;

use async_trait::async_trait;
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_flow_api::validate::{Kinds, SaveContext, validate};
use ever_one_flow_api::{CheckEnv, Document, Problem};
use ever_one_plugin_api::{ActionContext, invoke};
use serde_json::Value;

use crate::Deps;

/// A kind's save-time reads: an action of the registry, as the saver, and only a read (its
/// permission's verb is `read`).
pub(crate) struct SaverReads<'a> {
    pub(crate) deps: &'a Deps,
    pub(crate) principal: &'a Principal,
    pub(crate) workspace: WorkspaceId,
}

#[async_trait]
impl CheckEnv for SaverReads<'_> {
    async fn read(&self, action: &str, input: Value) -> Result<Value, OneError> {
        let found = self
            .deps
            .actions
            .get(action)
            .ok_or_else(|| OneError::not_found(format!("action `{action}`")))?;
        if !found.permission().ends_with(":read") {
            return Err(OneError::forbidden(format!(
                "a save-time check may only read; `{action}` needs `{}`",
                found.permission()
            )));
        }
        let cx = ActionContext {
            principal: self.principal.clone(),
            workspace: self.workspace,
        };
        invoke(&self.deps.actions, &self.deps.tenancy, &cx, action, input).await
    }

    fn workspace(&self) -> WorkspaceId {
        self.workspace
    }
}

/// The permissions `principal` holds in `workspace` (what a saved workflow's runs may do).
pub(crate) async fn permissions_of(
    deps: &Deps,
    principal: &Principal,
    workspace: WorkspaceId,
) -> Result<BTreeSet<String>, OneError> {
    Ok(deps
        .tenancy
        .effective_permissions(principal, workspace)
        .await?
        .unwrap_or_default())
}

/// Every problem of `document` for `principal` saving it in `workspace` (empty: it may be saved).
pub(crate) async fn problems(
    deps: &Deps,
    principal: &Principal,
    workspace: WorkspaceId,
    document: &Document,
) -> Result<Vec<Problem>, OneError> {
    let held = permissions_of(deps, principal, workspace).await?;
    // What a `run_workflow` step gives its child, the child acts on with its own saver's
    // rights; the parent's saver must hold them too.
    let handed = crate::reach::problems(deps, workspace, document, &held).await?;
    let may = move |permission: &str| held.contains(permission);
    let reads = SaverReads {
        deps,
        principal,
        workspace,
    };
    let kinds = Kinds::new(deps.steps.clone(), deps.triggers.clone());
    let cx = SaveContext {
        workspace,
        may: &may,
        env: Some(&reads),
    };
    let mut found = validate(document, &kinds, &cx).await;
    found.extend(crate::schedule::problems(document));
    found.extend(handed);
    Ok(found)
}
