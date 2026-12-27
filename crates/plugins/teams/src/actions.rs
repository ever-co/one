//! Team actions — what the assistant, `/v1/actions`, MCP and the CLI can do with teams.
//!
//! Each runs in the context's workspace with its permission already checked by
//! [`ever_one_plugin_api::invoke`]; each writes the same audit rows and events as the matching
//! HTTP route.

use std::str::FromStr as _;
use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError};
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_tenancy::{Access, workspaces};
use serde_json::{Value, json};

use crate::Deps;
use crate::service_accounts::{self, NewToken, Roll, TokenOp};
use crate::{bindings, check, federation};

fn upstream(e: impl std::fmt::Display) -> OneError {
    OneError::Upstream {
        service: "postgres".into(),
        message: e.to_string(),
    }
}

pub(crate) fn access(cx: &ActionContext) -> Result<Access, OneError> {
    Ok(Access {
        principal: cx.principal.clone(),
        account: cx
            .principal
            .account()
            .ok_or_else(|| OneError::forbidden("sign in required"))?,
        workspace: cx.workspace,
        scope: None,
    })
}

pub(crate) fn api_to_one(e: ever_one_http_api::ApiError) -> OneError {
    match e.status {
        400 | 422 => OneError::invalid(e.detail),
        403 => OneError::forbidden(e.detail),
        404 => OneError::not_found(e.detail),
        409 => OneError::Conflict(e.detail),
        _ => OneError::Upstream {
            service: "teams".into(),
            message: e.detail,
        },
    }
}

/// `teams.members` — who is in this team.
pub(crate) struct Members(pub(crate) Deps);

#[async_trait]
impl Action for Members {
    fn name(&self) -> &'static str {
        "teams.members"
    }
    fn description(&self) -> &'static str {
        "List the members of the current team with their roles."
    }
    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }
    fn permission(&self) -> &'static str {
        "teams:read"
    }
    async fn run(&self, cx: &ActionContext, _input: Value) -> Result<Value, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(upstream)?;
        let members = workspaces::members(&mut conn, cx.workspace)
            .await
            .map_err(OneError::from)?;
        Ok(json!(
            members
                .iter()
                .map(|m| json!({ "account_id": m.account_id.to_string(), "email": m.email, "name": m.name, "role": m.role }))
                .collect::<Vec<_>>()
        ))
    }
}

/// `access.check` — why someone may or may not use a permission somewhere (decision 28).
pub(crate) struct Check(pub(crate) Deps);

#[async_trait]
impl Action for Check {
    fn name(&self) -> &'static str {
        "access.check"
    }
    fn description(&self) -> &'static str {
        "Explain whether an account (you, unless a subject is given) holds a permission on the workspace, a project, an environment, a resource or a target: the role or binding that allows it, or who holds what is missing."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "permission": { "type": "string" },
                "subject": { "type": "object" },
                "scope": { "type": "object" }
            },
            "required": ["permission"],
            "additionalProperties": false
        })
    }
    fn permission(&self) -> &'static str {
        "teams:read"
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let body: check::CheckBody =
            serde_json::from_value(input).map_err(|e| OneError::invalid(e.to_string()))?;
        Ok(json!(
            check::check_in(&self.0, &access(cx)?, body)
                .await
                .map_err(api_to_one)?
        ))
    }
}

/// `teams.invite` — email an invitation.
pub(crate) struct Invite(pub(crate) Deps);

#[async_trait]
impl Action for Invite {
    fn name(&self) -> &'static str {
        "teams.invite"
    }
    fn description(&self) -> &'static str {
        "Invite someone to the current team by email, with a role (viewer, member, admin or a custom role)."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "email": { "type": "string", "format": "email" },
                "role": { "type": "string", "default": "member" }
            },
            "required": ["email"],
            "additionalProperties": false
        })
    }
    fn permission(&self) -> &'static str {
        "teams:invite"
    }
    /// Granting access is a privilege change: the assistant asks before it sends one.
    fn destructive(&self) -> bool {
        true
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let email = ever_one_auth::normalise_email(required_str(&input, "email")?)
            .ok_or_else(|| OneError::invalid("enter a valid email address"))?;
        let role = input
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("member")
            .trim();
        let access = access(cx)?;
        let mut tx = self.0.pool.begin().await.map_err(upstream)?;
        crate::check_invite(&self.0, &mut tx, &access, &email, role)
            .await
            .map_err(api_to_one)?;
        let id = crate::send_invitation(&self.0, &mut tx, &access, &email, role)
            .await
            .map_err(api_to_one)?;
        tx.commit().await.map_err(upstream)?;
        Ok(json!({ "invitation_id": id, "email": email, "role": role }))
    }
}

/// `teams.rename`.
pub(crate) struct Rename(pub(crate) Deps);

#[async_trait]
impl Action for Rename {
    fn name(&self) -> &'static str {
        "teams.rename"
    }
    fn description(&self) -> &'static str {
        "Rename the current team."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "name": { "type": "string", "minLength": 1, "maxLength": 64 } },
            "required": ["name"],
            "additionalProperties": false
        })
    }
    fn permission(&self) -> &'static str {
        "teams:manage"
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let name = crate::valid_team_name(required_str(&input, "name")?).map_err(api_to_one)?;
        let access = access(cx)?;
        let mut tx = self.0.pool.begin().await.map_err(upstream)?;
        workspaces::rename(&mut tx, cx.workspace, name)
            .await
            .map_err(OneError::from)?;
        crate::audit_entry(
            &mut tx,
            &access,
            "team.renamed",
            None,
            json!({ "name": name }),
        )
        .await
        .map_err(api_to_one)?;
        crate::publish(
            &mut tx,
            cx.workspace,
            "team.renamed",
            json!({ "name": name }),
        )
        .await
        .map_err(api_to_one)?;
        tx.commit().await.map_err(upstream)?;
        Ok(json!({ "name": name }))
    }
}

/// `teams.remove_member` — destructive: the assistant asks first.
pub(crate) struct RemoveMember(pub(crate) Deps);

#[async_trait]
impl Action for RemoveMember {
    fn name(&self) -> &'static str {
        "teams.remove_member"
    }
    fn description(&self) -> &'static str {
        "Remove a member (not the owner) from the current team, by account id or email."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "account_id": { "type": "string" },
                "email": { "type": "string" }
            },
            "additionalProperties": false
        })
    }
    fn permission(&self) -> &'static str {
        "teams:manage"
    }
    fn destructive(&self) -> bool {
        true
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let access = access(cx)?;
        let mut tx = self.0.pool.begin().await.map_err(upstream)?;
        let members = workspaces::members(&mut tx, cx.workspace)
            .await
            .map_err(OneError::from)?;
        let wanted_id = input
            .get("account_id")
            .and_then(Value::as_str)
            .and_then(|id| AccountId::from_str(id).ok());
        let wanted_email = input
            .get("email")
            .and_then(Value::as_str)
            .and_then(ever_one_auth::normalise_email);
        let member = members
            .iter()
            .find(|m| Some(m.account_id) == wanted_id || Some(&m.email) == wanted_email.as_ref())
            .ok_or_else(|| OneError::not_found("member"))?;
        if member.role == "owner" {
            return Err(OneError::forbidden(
                "transfer ownership before the owner leaves",
            ));
        }
        workspaces::remove_member(&mut tx, cx.workspace, member.account_id)
            .await
            .map_err(OneError::from)?;
        // Their role bindings and group places go with the membership (spec 044 / H23), as
        // the HTTP route does.
        ever_one_tenancy::bindings::forget_account(
            &mut tx,
            cx.workspace,
            &member.account_id.to_string(),
        )
        .await
        .map_err(upstream)?;
        // Their sessions bound to this team end with the membership (spec 011 I7), and their
        // open streams hear it at once, as the HTTP route does.
        for (account, session) in
            ever_one_auth::sessions::revoke_scoped(&mut tx, cx.workspace, member.account_id)
                .await
                .map_err(OneError::from)?
        {
            ever_one_db::OutboxWriter::append(
                &mut tx,
                &ever_one_core::PendingEvent::new(
                    format!("user:{account}"),
                    "session.revoked",
                    json!({ "session_id": session.to_string() }),
                ),
            )
            .await
            .map_err(OneError::from)?;
        }
        crate::audit_entry(
            &mut tx,
            &access,
            "member.removed",
            Some(format!("account:{}", member.account_id)),
            json!({ "role": member.role }),
        )
        .await
        .map_err(api_to_one)?;
        crate::publish(
            &mut tx,
            cx.workspace,
            "member.removed",
            json!({ "account_id": member.account_id.to_string() }),
        )
        .await
        .map_err(api_to_one)?;
        tx.commit().await.map_err(upstream)?;
        Ok(json!({ "removed": member.email }))
    }
}

/// The service account, token and trust rule actions (spec 044 / H23 decision 27): one type for
/// the twelve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccessKind {
    List,
    Create,
    Delete,
    Tokens,
    Issue,
    Token(TokenOp),
    Rules,
    AddRule,
    DropRule,
    Bindings,
    Bind,
    Unbind,
}

/// `access.service_accounts.*`, `access.tokens.*` and `access.federation.*`.
pub(crate) struct AccessAction(Deps, AccessKind);

const ACCOUNT_FIELD: &str = "service_account";

fn account_input(extra: &Value, required: &[&str]) -> Value {
    let mut properties = json!({
        ACCOUNT_FIELD: { "type": "string", "description": "The service account's name or id." }
    });
    if let (Some(all), Some(more)) = (properties.as_object_mut(), extra.as_object()) {
        all.extend(more.clone());
    }
    let mut needed = vec![ACCOUNT_FIELD];
    needed.extend_from_slice(required);
    json!({
        "type": "object",
        "properties": properties,
        "required": needed,
        "additionalProperties": false
    })
}

fn token_field() -> Value {
    json!({ "token_id": { "type": "string", "description": "The token's id." } })
}

#[async_trait]
impl Action for AccessAction {
    fn name(&self) -> &'static str {
        match self.1 {
            AccessKind::List => "access.service_accounts.list",
            AccessKind::Create => "access.service_accounts.create",
            AccessKind::Delete => "access.service_accounts.delete",
            AccessKind::Tokens => "access.tokens.list",
            AccessKind::Issue => "access.tokens.create",
            AccessKind::Token(TokenOp::Pause) => "access.tokens.pause",
            AccessKind::Token(TokenOp::Resume) => "access.tokens.resume",
            AccessKind::Token(TokenOp::Roll) => "access.tokens.roll",
            AccessKind::Token(TokenOp::Revoke) => "access.tokens.revoke",
            AccessKind::Rules => "access.federation.list",
            AccessKind::AddRule => "access.federation.create",
            AccessKind::DropRule => "access.federation.delete",
            AccessKind::Bindings => "access.bindings.list",
            AccessKind::Bind => "access.bindings.create",
            AccessKind::Unbind => "access.bindings.delete",
        }
    }
    fn description(&self) -> &'static str {
        match self.1 {
            AccessKind::List => {
                "List the team's service accounts (CI identities) with their live tokens."
            }
            AccessKind::Create => {
                "Create a service account: a guest of the team whose rights come only from role bindings."
            }
            AccessKind::Delete => {
                "Delete a service account: its tokens stop working and its role bindings go."
            }
            AccessKind::Tokens => "List a service account's live deploy tokens.",
            AccessKind::Issue => {
                "Create a deploy token (oned_…) for a service account; the key is shown once."
            }
            AccessKind::Token(TokenOp::Pause) => {
                "Pause a deploy token: it answers 401 until resumed."
            }
            AccessKind::Token(TokenOp::Resume) => "Resume a paused deploy token.",
            AccessKind::Token(TokenOp::Roll) => {
                "Roll a deploy token to a new secret, whose key is shown once; the old one works for the overlap."
            }
            AccessKind::Token(TokenOp::Revoke) => "Revoke a deploy token for good.",
            AccessKind::Rules => "List a service account's CI trust rules (keyless federation).",
            AccessKind::AddRule => {
                "Trust a CI provider's OIDC tokens for a service account: issuer, audience, claims."
            }
            AccessKind::DropRule => "Remove one of a service account's CI trust rules.",
            AccessKind::Bindings => {
                "List the team's role bindings: who holds which role on which project, environment or resource."
            }
            AccessKind::Bind => {
                "Give a member, service account or group a role on a project, environment, resource or the team."
            }
            AccessKind::Unbind => "Remove a role binding.",
        }
    }
    fn input_schema(&self) -> Value {
        match self.1 {
            AccessKind::List => {
                json!({ "type": "object", "properties": {}, "additionalProperties": false })
            }
            AccessKind::Create => json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "pattern": "^[a-z][a-z0-9-]{1,40}$" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
            AccessKind::Delete | AccessKind::Tokens | AccessKind::Rules => {
                account_input(&json!({}), &[])
            }
            AccessKind::AddRule => account_input(
                &json!({
                    "issuer": { "type": "string", "description": "e.g. https://token.actions.githubusercontent.com" },
                    "audience": { "type": "string" },
                    "claims": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "claim -> exact value or glob (*), e.g. {\"repository\": \"acme/shop\", \"ref\": \"refs/heads/main\"}"
                    }
                }),
                &["issuer", "claims"],
            ),
            AccessKind::Bindings => json!({
                "type": "object",
                "properties": {
                    "subject": { "type": "string", "description": "Only this account's or group's." }
                },
                "additionalProperties": false
            }),
            AccessKind::Bind => json!({
                "type": "object",
                "properties": {
                    "subject": { "type": "object", "description": "{\"account\": id}, {\"service_account\": name} or {\"group\": id}" },
                    "grant": { "type": "object", "description": "{\"preset\": name}, {\"level\": name} or {\"role\": name}" },
                    "scope": { "type": "object", "description": "{\"workspace\": true}, {\"project\": id}, {\"environment\": id}, {\"resource\": id} or {\"target\": id}" },
                    "condition": { "type": "object" },
                    "expires_at": { "type": "string", "format": "date-time" }
                },
                "required": ["subject", "grant", "scope"],
                "additionalProperties": false
            }),
            AccessKind::Unbind => json!({
                "type": "object",
                "properties": { "binding_id": { "type": "string" } },
                "required": ["binding_id"],
                "additionalProperties": false
            }),
            AccessKind::DropRule => {
                account_input(&json!({ "rule_id": { "type": "string" } }), &["rule_id"])
            }
            AccessKind::Issue => account_input(
                &json!({
                    "name": { "type": "string", "maxLength": 64 },
                    "expires_in_days": { "type": "integer", "minimum": 1, "maximum": 730 },
                    "restrict": { "type": "array", "items": { "type": "object" } },
                    "allowed_cidrs": { "type": "array", "items": { "type": "string" } },
                    "rate_limit_per_minute": { "type": "integer", "minimum": 1, "maximum": 100_000 }
                }),
                &["name"],
            ),
            AccessKind::Token(TokenOp::Roll) => {
                let mut fields = token_field();
                fields["overlap_minutes"] =
                    json!({ "type": "integer", "minimum": 0, "maximum": 1440 });
                account_input(&fields, &["token_id"])
            }
            AccessKind::Token(_) => account_input(&token_field(), &["token_id"]),
        }
    }
    fn permission(&self) -> &'static str {
        match self.1 {
            AccessKind::List | AccessKind::Tokens | AccessKind::Rules | AccessKind::Bindings => {
                "access:read"
            }
            _ => "access:manage",
        }
    }
    fn destructive(&self) -> bool {
        matches!(
            self.1,
            AccessKind::Delete
                | AccessKind::Token(TokenOp::Revoke)
                | AccessKind::DropRule
                | AccessKind::Unbind
        )
    }
    /// A deploy token's key is issued here and kept only as a hash.
    fn shown_once(&self) -> &'static [&'static str] {
        match self.1 {
            AccessKind::Issue | AccessKind::Token(TokenOp::Roll) => &["/key"],
            _ => &[],
        }
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let access = access(cx)?;
        let deps = &self.0;
        let account = || required_str(&input, ACCOUNT_FIELD);
        let answer = match self.1 {
            AccessKind::List => json!(
                service_accounts::list_in(deps, &access)
                    .await
                    .map_err(api_to_one)?
            ),
            AccessKind::Create => json!(
                service_accounts::create_in(deps, &access, required_str(&input, "name")?)
                    .await
                    .map_err(api_to_one)?
            ),
            AccessKind::Delete => {
                service_accounts::delete_in(deps, &access, account()?)
                    .await
                    .map_err(api_to_one)?;
                json!({ "deleted": account()? })
            }
            AccessKind::Tokens => json!(
                service_accounts::tokens_of(deps, &access, account()?)
                    .await
                    .map_err(api_to_one)?
            ),
            AccessKind::Issue => {
                let body: NewToken = serde_json::from_value(json!({
                    "name": input.get("name"),
                    "expires_in_days": input.get("expires_in_days"),
                    "restrict": input.get("restrict"),
                    "allowed_cidrs": input.get("allowed_cidrs").cloned().unwrap_or_else(|| json!([])),
                    "rate_limit_per_minute": input.get("rate_limit_per_minute"),
                }))
                .map_err(|e| OneError::invalid(e.to_string()))?;
                json!(
                    service_accounts::issue_in(deps, &access, account()?, body)
                        .await
                        .map_err(api_to_one)?
                )
            }
            AccessKind::Bindings => json!(
                bindings::list_in(deps, &access, input.get("subject").and_then(Value::as_str))
                    .await
                    .map_err(api_to_one)?
            ),
            AccessKind::Bind => {
                let body: bindings::NewBindingBody =
                    serde_json::from_value(input).map_err(|e| OneError::invalid(e.to_string()))?;
                json!(
                    bindings::create_in(deps, &access, body)
                        .await
                        .map_err(api_to_one)?
                )
            }
            AccessKind::Unbind => {
                let id = required_str(&input, "binding_id")?;
                bindings::delete_in(deps, &access, id)
                    .await
                    .map_err(api_to_one)?;
                json!({ "deleted": id })
            }
            AccessKind::Rules => json!(
                federation::list_in(deps, &access, account()?)
                    .await
                    .map_err(api_to_one)?
            ),
            AccessKind::AddRule => {
                let body: federation::NewRule = serde_json::from_value(json!({
                    "issuer": input.get("issuer"),
                    "audience": input.get("audience"),
                    "claims": input.get("claims"),
                }))
                .map_err(|e| OneError::invalid(e.to_string()))?;
                json!(
                    federation::create_in(deps, &access, account()?, body)
                        .await
                        .map_err(api_to_one)?
                )
            }
            AccessKind::DropRule => {
                let rule = required_str(&input, "rule_id")?;
                federation::delete_in(deps, &access, account()?, rule)
                    .await
                    .map_err(api_to_one)?;
                json!({ "deleted": rule })
            }
            AccessKind::Token(op) => {
                let roll = Roll {
                    overlap_minutes: input.get("overlap_minutes").and_then(Value::as_i64),
                };
                let token = required_str(&input, "token_id")?;
                service_accounts::token_op_in(deps, &access, account()?, token, op, roll)
                    .await
                    .map_err(api_to_one)?
                    .unwrap_or_else(|| json!({ "token_id": token, "done": true }))
            }
        };
        Ok(answer)
    }
}

/// All team actions.
pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    let mut all: Vec<Arc<dyn Action>> = vec![
        Arc::new(Members(deps.clone())),
        Arc::new(Check(deps.clone())),
        Arc::new(Invite(deps.clone())),
        Arc::new(Rename(deps.clone())),
        Arc::new(RemoveMember(deps.clone())),
    ];
    for kind in [
        AccessKind::List,
        AccessKind::Create,
        AccessKind::Delete,
        AccessKind::Tokens,
        AccessKind::Issue,
        AccessKind::Token(TokenOp::Pause),
        AccessKind::Token(TokenOp::Resume),
        AccessKind::Token(TokenOp::Roll),
        AccessKind::Token(TokenOp::Revoke),
        AccessKind::Rules,
        AccessKind::AddRule,
        AccessKind::DropRule,
        AccessKind::Bindings,
        AccessKind::Bind,
        AccessKind::Unbind,
    ] {
        all.push(Arc::new(AccessAction(deps.clone(), kind)));
    }
    all.extend(crate::groups::actions(deps));
    all.extend(crate::support::actions(deps));
    all.extend(crate::audit::actions(deps));
    all.extend(crate::exports::actions(deps));
    all
}
