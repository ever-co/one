//! People connect with temporary logins (spec 035 / H14 decision 20; A-H14-16).
//!
//! `databases.ephemeral_credential` makes a login that only its caller ever sees: a member of the
//! database's `ro` role, or of its `app` role with `write` (which also needs `databases:write`),
//! that the engine itself refuses once its TTL passes (`VALID UNTIL`). Its password is made here,
//! given to the op on standard input like any other value, answered once
//! ([`Action::shown_once`]) and never stored, so it can equal no other password. The call is
//! audited by the login's name; `databases.ephemeral_revoke` drops the login once its TTL ends.
//!
//! The login is made through the target's `exec`, so a database on a target without it (a
//! node yet) or one an operator runs is refused with the reason.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{Authorizer as _, OneError};
use ever_one_database_engine_api::{DbSpec, Mode, RoleKind, RoleSpec, Slot, TempLogin, UrlMode};
use ever_one_deploy_api::workload::SecretRef;
use ever_one_deploy_api::workload_target::Subject;
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_programs::{
    Flow, OnConflict, Program, Spec, StartOptions, Starter, StepCx, StepError, StepResult, Until,
};
use ever_one_resources_api::ResourceSpecs;
use ever_one_tenancy::TenancyAuthorizer;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;

use crate::credentials::{Place, backend_of, password};
use crate::ops::{OpFailure, Runner};

/// The revoke program's kind.
pub(crate) const REVOKE: &str = "databases.ephemeral_revoke";

/// The reference a temporary login's password goes by: it pins no stored value, so the op
/// runner takes it from what the call holds.
const PASSWORD_REF: &str = "TMP_PASSWORD";

/// The longest a temporary login lives (decision 20: an hour).
const TTL_MAX: u32 = 3600;

/// A temporary login's name: `tmp_<account>_<ulid>`, lower case letters, digits and `_`, at most
/// 52 characters (an identifier every engine takes).
fn login_name(account: Option<&str>) -> String {
    let who: String = account
        .unwrap_or("staff")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let who = &who[who.len().saturating_sub(20)..];
    format!("tmp_{who}_{}", ulid::Ulid::new().to_string().to_lowercase())
}

/// The role a temporary login joins (decision 20): the database's `ro` role, or its `app` role
/// with `write`.
fn member_of(roles: &[RoleSpec], write: bool) -> Option<RoleSpec> {
    let kind = if write { RoleKind::App } else { RoleKind::Ro };
    roles.iter().find(|r| r.kind == kind).cloned()
}

/// The action.
pub(crate) struct EphemeralCredential {
    pub(crate) pool: PgPool,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) specs: ResourceSpecs,
    pub(crate) runner: Runner,
    pub(crate) starter: Option<Starter>,
}

#[async_trait]
impl Action for EphemeralCredential {
    fn name(&self) -> &'static str {
        "databases.ephemeral_credential"
    }

    fn description(&self) -> &'static str {
        "A temporary login to a database for a person (H18's `db shell`): read-only, or with `write` (which needs `databases:write`) the app role's rights, refused by the engine once its TTL (an hour at most) passes. The answer carries its password and URL, shown once and never again; nothing stores them."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {
            "database": { "type": "string", "description": "The database resource's id (res_…)" },
            "write": { "type": "boolean", "description": "The app role's rights instead of read-only (needs databases:write)" },
            "ttl_seconds": { "type": "integer", "minimum": 1, "maximum": TTL_MAX, "description": "How long it lives (default and most: 3600)" }
        }, "required": ["database"], "additionalProperties": false })
    }

    fn permission(&self) -> &'static str {
        crate::CONNECT
    }

    fn shown_once(&self) -> &'static [&'static str] {
        &["/password", "/url"]
    }

    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let resource = input["database"]
            .as_str()
            .ok_or_else(|| OneError::invalid("invalid-input: `database` is a database's id"))?;
        let write = input["write"].as_bool().unwrap_or(false);
        let ttl = input["ttl_seconds"]
            .as_u64()
            .map_or(Ok(TTL_MAX), |t| u32::try_from(t).map_err(|_| ()))
            .ok()
            .filter(|t| (1..=TTL_MAX).contains(t))
            .ok_or_else(|| OneError::invalid("invalid-input: `ttl_seconds` is 1 to 3600"))?;
        if write {
            self.tenancy
                .authorize(&cx.principal, cx.workspace, crate::WRITE)
                .await?;
        }
        let made = self.make(cx, resource, write, ttl).await?;
        Ok(made)
    }
}

impl EphemeralCredential {
    #[allow(
        clippy::too_many_lines,
        reason = "one call: the database, the login's ops, its revocation, the audit and the answer"
    )]
    async fn make(
        &self,
        cx: &ActionContext,
        resource: &str,
        write: bool,
        ttl: u32,
    ) -> Result<Value, OneError> {
        let snapshot = self
            .specs
            .get(resource)
            .await?
            .filter(|s| {
                !s.deleted && s.workspace == cx.workspace && s.kind == crate::kind::DATABASE.id
            })
            .ok_or_else(|| OneError::not_found(format!("database {resource}")))?;
        let spec = serde_json::from_value::<DbSpec>(snapshot.spec.clone())
            .map_err(|e| OneError::invalid(format!("the database's spec does not read: {e}")))?;
        if spec.mode == Mode::Attach {
            return Err(OneError::invalid(
                "ephemeral_unavailable: an attached database is the fleet's shared cluster's; connect through the fleet",
            ));
        }
        let target = snapshot
            .placement
            .as_ref()
            .map(|p| p.target.clone())
            .ok_or_else(|| {
                OneError::invalid("ephemeral_unavailable: the database is not placed")
            })?;
        let row = self
            .runner
            .directory
            .resolve(&target)
            .await?
            .ok_or_else(|| OneError::invalid(format!("the target `{target}` is gone")))?;
        if let Some(why) = crate::bootstrap::not_here(&row) {
            return Err(OneError::invalid(format!(
                "ephemeral_unavailable: a temporary login is made in the database's process, and on `{}` it is {why} (spec 035 / H14)",
                row.name
            )));
        }
        let driver = crate::drivers()
            .get(&spec.engine)
            .ok_or_else(|| OneError::invalid(format!("no driver of `{}`", spec.engine)))?;
        let role = member_of(&spec.roles_in_force(&snapshot.name), write).ok_or_else(|| {
            OneError::invalid(format!(
                "ephemeral_unavailable: the database has no `{}` role to join",
                if write { "app" } else { "ro" }
            ))
        })?;
        let place = Place {
            workspace: cx.workspace,
            project: &snapshot.project_id,
            environment: &snapshot.environment,
            resource: &snapshot.name,
            cluster_namespace: None,
            backend: backend_of(&spec),
        };
        let db = crate::kind::context(&spec, place);
        let account = cx.principal.account().map(|a| a.to_string());
        let login = TempLogin {
            login: login_name(account.as_deref()),
            password: SecretRef {
                name: PASSWORD_REF.to_owned(),
                pinned: Vec::new(),
            },
            member_of: role.clone(),
            ttl_seconds: ttl,
        };
        let ops = driver
            .temp_login_ops(&spec, &db, &login)
            .map_err(|p| OneError::invalid(format!("{p:?}")))?;
        let value = password()?;
        let subject = Subject::new(
            cx.workspace,
            snapshot.project_id.clone(),
            snapshot.environment_id.clone(),
            snapshot.id.clone(),
        );
        let given = BTreeMap::from([(PASSWORD_REF.to_owned(), value.clone())]);
        self.runner
            .run_with(&target, &subject, &spec, &ops, &given)
            .await
            .map_err(|e| match e {
                OpFailure::Transient(why) => {
                    OneError::conflict(format!("ephemeral_unavailable: {why}; try again shortly"))
                }
                OpFailure::Refused(why) => OneError::invalid(why),
            })?;
        let expires = OffsetDateTime::now_utc() + Duration::from_secs(u64::from(ttl));
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| OneError::Internal(e.to_string()))?;
        if let Some(starter) = &self.starter {
            starter
                .start::<Revoke>(
                    &mut tx,
                    Some(&snapshot.id),
                    &RevokeState {
                        resource: snapshot.id.clone(),
                        login: login.login.clone(),
                        until: expires.unix_timestamp(),
                    },
                    StartOptions {
                        workspace: Some(cx.workspace),
                        created_by: cx.principal.account().map(|a| a.to_string()),
                        on_conflict: Some(OnConflict::Queue),
                    },
                )
                .await?;
        }
        ever_one_audit::record(
            &mut tx,
            &ever_one_audit::Entry::new(&cx.principal, "databases.ephemeral_credential")
                .in_workspace(cx.workspace)
                .target(format!("resource:{}", snapshot.id))
                .data(json!({
                    "login": login.login,
                    "role": role.name,
                    "write": write,
                    "ttl_seconds": ttl,
                })),
        )
        .await
        .map_err(OneError::from)?;
        tx.commit()
            .await
            .map_err(|e| OneError::Internal(e.to_string()))?;
        let url = driver
            .connection(&spec, &db, &role, Slot::A, UrlMode::Direct)
            .ok()
            .map(|mut parts| {
                parts.user.clone_from(&login.login);
                parts.render(value.expose())
            });
        Ok(json!({
            "login": login.login,
            "password": value.expose(),
            "url": url,
            "host": db.endpoint.host,
            "port": db.endpoint.port,
            "database": role.database,
            "role": role.name,
            "write": write,
            "expires_at": expires.format(&time::format_description::well_known::Rfc3339).ok(),
        }))
    }
}

/// What the revoke program remembers: the login, by name, and when it ends (never a value).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RevokeState {
    pub(crate) resource: String,
    pub(crate) login: String,
    /// Unix seconds.
    pub(crate) until: i64,
}

/// `databases.ephemeral_revoke`: waits for a temporary login's TTL, then drops it (the engine has
/// refused it since; this leaves nothing behind).
pub(crate) struct Revoke {
    pub(crate) specs: ResourceSpecs,
    pub(crate) runner: Runner,
}

#[async_trait]
impl Program for Revoke {
    const KIND: &'static str = REVOKE;
    type State = RevokeState;

    fn spec(&self) -> Spec {
        Spec {
            start: "wait",
            max_attempts: 20,
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut RevokeState) -> StepResult {
        match cx.label() {
            "wait" => {
                let until = OffsetDateTime::from_unix_timestamp(state.until)
                    .map_err(StepError::permanent)?;
                if cx.now() < until {
                    return Ok(Flow::Wait {
                        until: Until::At(until),
                        poll: None,
                    });
                }
                Ok(Flow::next("drop"))
            }
            "drop" => self.drop_login(state).await,
            other => Err(StepError::permanent(format!("no step `{other}`"))),
        }
    }
}

impl Revoke {
    async fn drop_login(&self, state: &RevokeState) -> StepResult {
        let snapshot = match self.specs.get(&state.resource).await {
            Ok(Some(s)) if !s.deleted => s,
            Ok(_) => return Flow::done(&json!({ "dropped": false, "why": "gone" })),
            Err(e) => return Err(StepError::transient(e)),
        };
        let (Ok(spec), Some(target)) = (
            serde_json::from_value::<DbSpec>(snapshot.spec.clone()),
            snapshot.placement.as_ref().map(|p| p.target.clone()),
        ) else {
            return Flow::done(&json!({ "dropped": false, "why": "not placed" }));
        };
        let Some(driver) = crate::drivers().get(&spec.engine) else {
            return Err(StepError::permanent(format!(
                "no driver of `{}`",
                spec.engine
            )));
        };
        let place = Place {
            workspace: snapshot.workspace,
            project: &snapshot.project_id,
            environment: &snapshot.environment,
            resource: &snapshot.name,
            cluster_namespace: None,
            backend: backend_of(&spec),
        };
        let db = crate::kind::context(&spec, place);
        let ops = driver.drop_login_ops(&spec, &db, &state.login);
        let subject = Subject::new(
            snapshot.workspace,
            snapshot.project_id.clone(),
            snapshot.environment_id.clone(),
            snapshot.id.clone(),
        );
        match self.runner.run(&target, &subject, &spec, &ops).await {
            Ok(()) => Flow::done(&json!({ "dropped": true })),
            Err(OpFailure::Transient(why)) => Err(StepError::transient(why)),
            Err(OpFailure::Refused(why)) => Err(StepError::permanent(why)),
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_database_engine_api::{RoleKind, RoleSpec};

    use super::{login_name, member_of};

    /// Decision 20: a login's name is an identifier every engine takes, its own each time.
    #[test]
    fn a_temporary_login_is_named_for_its_account_and_unique() {
        let a = login_name(Some("acc_01JABCDEFGHJKMNPQRSTVWXYZ0"));
        let b = login_name(Some("acc_01JABCDEFGHJKMNPQRSTVWXYZ0"));
        assert_ne!(a, b);
        assert!(a.starts_with("tmp_") && a.len() <= 52, "{a}");
        assert!(
            a.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
            "{a}"
        );
        assert!(login_name(None).starts_with("tmp_staff_"));
    }

    /// A-H14-16: read-only without `write`; with it, the app role.
    #[test]
    fn a_temporary_login_joins_ro_or_app() {
        let roles = [RoleSpec::of(RoleKind::App), RoleSpec::of(RoleKind::Ro)];
        assert_eq!(member_of(&roles, false).unwrap().kind, RoleKind::Ro);
        assert_eq!(member_of(&roles, true).unwrap().kind, RoleKind::App);
        assert!(member_of(&roles[..1], false).is_none());
    }
}
