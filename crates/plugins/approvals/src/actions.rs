//! The approvals actions (spec 044 / H23 §3.6): what the assistant, `/v1/actions`, MCP and
//! the CLI can do with rules and requests, through the same functions as the routes under
//! `/v1/approvals`, so each writes the same audit rows and events.
//!
//! A rule's actions act on the environment their input names; a request's on the request's
//! environment; the listing shows the requests of environments the caller reads. Deciding stays a
//! person's (an assistant is refused, and an API key is refused where the rule asks for a recent
//! sign-in), and so does overriding (decision 21).

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{AccessScope, OneError};
use ever_one_http_api::ApiError;
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext, Scoping};
use serde_json::{Value, json};

use crate::{Deps, MANAGE, OverrideBody, READ, Rule};

/// One of the ten operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    RuleGet,
    RuleSet,
    RuleDelete,
    RuleOverride,
    List,
    Get,
    Approve,
    Reject,
    Cancel,
    Override,
}

const ALL: [Op; 10] = [
    Op::RuleGet,
    Op::RuleSet,
    Op::RuleDelete,
    Op::RuleOverride,
    Op::List,
    Op::Get,
    Op::Approve,
    Op::Reject,
    Op::Cancel,
    Op::Override,
];

/// An approvals action.
pub(crate) struct ApprovalsAction(Deps, Op);

/// Every approvals action.
pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    ALL.into_iter()
        .map(|op| Arc::new(ApprovalsAction(deps.clone(), op)) as Arc<dyn Action>)
        .collect()
}

fn one(e: ApiError) -> OneError {
    match e.status {
        400 | 422 => OneError::invalid(e.detail),
        403 => OneError::forbidden(e.detail),
        404 => OneError::not_found(e.detail),
        409 => OneError::Conflict(e.detail),
        _ => OneError::Upstream {
            service: "approvals".into(),
            message: e.detail,
        },
    }
}

fn answer(value: impl serde::Serialize) -> Result<Value, OneError> {
    serde_json::to_value(value).map_err(|e| OneError::internal(e.to_string()))
}

fn schema(properties: &Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

impl Op {
    const fn on_rule(self) -> bool {
        matches!(
            self,
            Self::RuleGet | Self::RuleSet | Self::RuleDelete | Self::RuleOverride
        )
    }
}

#[async_trait]
impl Action for ApprovalsAction {
    fn name(&self) -> &'static str {
        match self.1 {
            Op::RuleGet => "approvals.rules.get",
            Op::RuleSet => "approvals.rules.put",
            Op::RuleDelete => "approvals.rules.delete",
            Op::RuleOverride => "approvals.rules.override",
            Op::List => "approvals.requests.list",
            Op::Get => "approvals.requests.get",
            Op::Approve => "approvals.requests.approve",
            Op::Reject => "approvals.requests.reject",
            Op::Cancel => "approvals.requests.cancel",
            Op::Override => "approvals.requests.override",
        }
    }

    fn description(&self) -> &'static str {
        match self.1 {
            Op::RuleGet => "Show an environment's approval rule: approvals, approvers, freezes.",
            Op::RuleSet => {
                "Set an environment's approval rule: how many approvals, by whom, allowed refs, checks, wait, recent sign-in, freezes."
            }
            Op::RuleDelete => "Remove an environment's approval rule.",
            Op::RuleOverride => {
                "Lift an environment's freezes for a while (60 minutes by default), with a reason of 20 characters or more; its approvals are still asked for."
            }
            Op::List => {
                "List approval requests on environments you can read, newest first, optionally in one state."
            }
            Op::Get => "Show one approval request with its decisions.",
            Op::Approve => {
                "Approve a request you may decide (not your own); a rule may ask for a recent sign-in."
            }
            Op::Reject => "Reject a request you may decide, with an optional comment.",
            Op::Cancel => {
                "Cancel a pending request: your own, or any on an environment you manage."
            }
            Op::Override => {
                "Override the approvals a request waits for, with a reason of 20 characters or more."
            }
        }
    }

    fn input_schema(&self) -> Value {
        let environment = json!({ "type": "string", "description": "The environment's id." });
        let request = json!({ "type": "string", "description": "The request's id." });
        let reason = json!({ "type": "string", "minLength": 20, "maxLength": 1000 });
        match self.1 {
            Op::RuleGet | Op::RuleDelete => {
                schema(&json!({ "environment": environment }), &["environment"])
            }
            Op::RuleSet => schema(
                &json!({ "environment": environment, "rule": { "type": "object" } }),
                &["environment", "rule"],
            ),
            Op::RuleOverride => schema(
                &json!({ "environment": environment, "reason": reason,
                         "minutes": { "type": "integer", "minimum": 1, "maximum": 1440 } }),
                &["environment", "reason"],
            ),
            Op::List => schema(
                &json!({ "state": { "type": "string",
                                    "enum": ["pending", "approved", "rejected", "expired",
                                             "void", "used", "canceled"] } }),
                &[],
            ),
            Op::Get | Op::Cancel => schema(&json!({ "request": request }), &["request"]),
            Op::Approve | Op::Reject => schema(
                &json!({ "request": request,
                         "comment": { "type": "string", "maxLength": 1000 } }),
                &["request"],
            ),
            Op::Override => schema(
                &json!({ "request": request, "reason": reason }),
                &["request", "reason"],
            ),
        }
    }

    fn permission(&self) -> &'static str {
        match self.1 {
            Op::RuleSet | Op::RuleDelete | Op::RuleOverride | Op::Override => MANAGE,
            Op::RuleGet | Op::List | Op::Get | Op::Approve | Op::Reject | Op::Cancel => READ,
        }
    }

    fn destructive(&self) -> bool {
        matches!(
            self.1,
            Op::RuleDelete | Op::RuleOverride | Op::Cancel | Op::Override
        )
    }

    /// Deciding is checked with `approvals:read` (the request decides who may decide) but it is
    /// a change.
    fn read_only(&self) -> bool {
        matches!(self.1, Op::RuleGet | Op::List | Op::Get)
    }

    fn scoping(&self) -> Scoping {
        if self.1 == Op::List {
            Scoping::Filtered
        } else {
            Scoping::Object
        }
    }

    async fn object_scope(
        &self,
        cx: &ActionContext,
        input: &Value,
    ) -> Result<AccessScope, OneError> {
        if self.1.on_rule() {
            let environment = required_str(input, "environment")?.to_owned();
            crate::environment_scope(self.0.catalog.clone(), cx.workspace, environment).await
        } else {
            let request = required_str(input, "request")?.to_owned();
            crate::request_scope(self.0.clone(), cx.workspace, request).await
        }
    }

    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let deps = &self.0;
        let principal = &cx.principal;
        let text = |key: &str| input.get(key).and_then(Value::as_str);
        match self.1 {
            Op::RuleGet => answer(
                crate::get_rule_in(deps, principal, required_str(&input, "environment")?)
                    .await
                    .map_err(one)?,
            ),
            Op::RuleSet => {
                let rule: Rule =
                    serde_json::from_value(input.get("rule").cloned().unwrap_or_default())
                        .map_err(|e| OneError::invalid(format!("rule: {e}")))?;
                answer(
                    crate::put_rule_in(deps, principal, required_str(&input, "environment")?, rule)
                        .await
                        .map_err(one)?,
                )
            }
            Op::RuleDelete => {
                let environment = required_str(&input, "environment")?;
                crate::delete_rule_in(deps, principal, environment)
                    .await
                    .map_err(one)?;
                Ok(json!({ "environment": environment, "deleted": true }))
            }
            Op::RuleOverride => {
                let body = OverrideBody {
                    reason: required_str(&input, "reason")?.to_owned(),
                    minutes: input
                        .get("minutes")
                        .and_then(Value::as_u64)
                        .map(|m| u32::try_from(m).unwrap_or(u32::MAX)),
                };
                answer(
                    crate::override_freezes_in(
                        deps,
                        principal,
                        required_str(&input, "environment")?,
                        &body,
                    )
                    .await
                    .map_err(one)?,
                )
            }
            Op::List => answer(
                crate::list_requests_in(deps, principal, text("state"))
                    .await
                    .map_err(one)?,
            ),
            Op::Get => answer(
                crate::get_request_in(deps, principal, required_str(&input, "request")?)
                    .await
                    .map_err(one)?,
            ),
            Op::Approve | Op::Reject => answer(
                crate::decide(
                    deps,
                    principal,
                    required_str(&input, "request")?,
                    self.1 == Op::Approve,
                    text("comment"),
                )
                .await
                .map_err(one)?
                .0,
            ),
            Op::Cancel => answer(
                crate::cancel_request(deps, principal, required_str(&input, "request")?)
                    .await
                    .map_err(one)?
                    .0,
            ),
            Op::Override => answer(
                crate::override_request(
                    deps,
                    principal,
                    required_str(&input, "request")?,
                    required_str(&input, "reason")?,
                )
                .await
                .map_err(one)?
                .0,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ALL, Op};

    #[test]
    fn ten_actions_with_their_permissions() {
        assert_eq!(ALL.len(), 10);
        assert!(Op::RuleGet.on_rule() && Op::RuleOverride.on_rule());
        assert!(!Op::Approve.on_rule() && !Op::List.on_rule());
    }
}
