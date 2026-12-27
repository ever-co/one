//! Approval rules (spec 044 / H23 decision 18): one per environment, and what a deployment there
//! needs according to it.

use std::time::Duration;

use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::pipeline::{ApprovalRequirement, DeployTrigger};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;

/// The actions a rule may apply to.
pub const ACTIONS: [&str; 7] = [
    "deploy",
    "promote",
    "rollback",
    "delete",
    "rollout-wave",
    "bulk-delete",
    "restore",
];

/// Who: an account or a group of the workspace (service accounts never approve).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Subject {
    /// A member.
    Account(String),
    /// A group.
    Group(String),
}

/// A freeze: no trigger deploys in it, manual ones included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Freeze {
    /// From.
    #[serde(with = "time::serde::rfc3339")]
    pub from: OffsetDateTime,
    /// Until.
    #[serde(with = "time::serde::rfc3339")]
    pub to: OffsetDateTime,
    /// Why, shown to whoever is refused.
    pub reason: String,
}

fn default_applies_to() -> Vec<String> {
    vec!["deploy".into(), "promote".into(), "rollback".into()]
}

const fn yes() -> bool {
    true
}

/// A rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// Distinct approvals needed, never the requester's own: 0 to 5.
    #[serde(default)]
    pub required_approvals: u8,
    /// Who may approve (empty: holders of `deployments:approve` there).
    #[serde(default)]
    pub approvers: Vec<Subject>,
    /// Who may deploy here (empty: holders of `deploy` there).
    #[serde(default)]
    pub deployers: Vec<Subject>,
    /// The refs a release may come from (globs); empty: any.
    #[serde(default)]
    pub allowed_refs: Vec<String>,
    /// Commit checks that must be green.
    #[serde(default)]
    pub require_checks: Vec<String>,
    /// Minutes to wait after the last approval: 0 to 1,440.
    #[serde(default)]
    pub wait_minutes: u32,
    /// An approval counts only from a session signed in or re-proved this recently: 0 (off) to
    /// 1,440 minutes.
    #[serde(default)]
    pub recent_auth_minutes: u32,
    /// Freezes.
    #[serde(default)]
    pub freeze: Vec<Freeze>,
    /// Hours a deployment waits for its approvals: 1 to 720 (72 when absent).
    #[serde(default)]
    pub timeout_hours: Option<u32>,
    /// What the rule applies to (default: deploy, promote, rollback).
    #[serde(default = "default_applies_to")]
    pub applies_to: Vec<String>,
    /// A rollback to a release that already ran here needs no approval (default true).
    #[serde(default = "yes")]
    pub rollback_without_approval: bool,
}

impl Rule {
    /// Checks the rule's fields.
    ///
    /// # Errors
    /// What is wrong, for the person.
    pub fn check(&self) -> Result<(), String> {
        if self.required_approvals > 5 {
            return Err("required_approvals is 0 to 5".into());
        }
        if self.wait_minutes > 1440 || self.recent_auth_minutes > 1440 {
            return Err("wait_minutes and recent_auth_minutes are 0 to 1,440".into());
        }
        if self.timeout_hours.is_some_and(|h| !(1..=720).contains(&h)) {
            return Err("timeout_hours is 1 to 720".into());
        }
        if self.approvers.len() > 50 || self.deployers.len() > 50 {
            return Err("at most 50 approvers and 50 deployers".into());
        }
        if let Some(bad) = self
            .applies_to
            .iter()
            .find(|a| !ACTIONS.contains(&a.as_str()))
        {
            return Err(format!(
                "`{bad}` is not an action a rule applies to ({})",
                ACTIONS.join(", ")
            ));
        }
        if self.applies_to.is_empty() {
            return Err("a rule applies to at least one action".into());
        }
        if self.allowed_refs.len() > 20 || self.require_checks.len() > 20 {
            return Err("at most 20 refs and 20 checks".into());
        }
        if self
            .allowed_refs
            .iter()
            .chain(&self.require_checks)
            .any(|r| r.is_empty() || r.len() > 200)
        {
            return Err("a ref or check is 1 to 200 characters".into());
        }
        if self.freeze.len() > 20 {
            return Err("at most 20 freezes".into());
        }
        if let Some(f) = self
            .freeze
            .iter()
            .find(|f| f.to <= f.from || f.reason.trim().is_empty() || f.reason.len() > 500)
        {
            return Err(format!(
                "a freeze ends after it starts and gives a reason of at most 500 characters (from {})",
                f.from
            ));
        }
        Ok(())
    }

    /// The freeze in force at `now`, if any.
    #[must_use]
    pub fn frozen_at(&self, now: OffsetDateTime) -> Option<&Freeze> {
        self.freeze.iter().find(|f| f.from <= now && now < f.to)
    }

    /// Whether the rule applies to `action`: it names it, and it is not a rollback the rule lets
    /// through.
    #[must_use]
    pub fn applies(&self, action: &str) -> bool {
        self.applies_to.iter().any(|a| a == action)
            && !(action == "rollback" && self.rollback_without_approval)
    }

    /// Whether `action` waits for people under this rule: it applies, and asks for at least one
    /// approval.
    #[must_use]
    pub fn holds(&self, action: &str) -> bool {
        self.required_approvals > 0 && self.applies(action)
    }
}

impl Freeze {
    /// What whoever is refused reads.
    #[must_use]
    pub fn refusal(&self) -> String {
        let until = self
            .to
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default();
        format!("the environment is frozen until {until}: {}", self.reason)
    }
}

/// The action a deployment's trigger asks for; `None` for what no rule holds up (the pipeline's
/// own rollback after a failed verification, a restart of the running release, a preview).
#[must_use]
pub fn action_of(trigger: DeployTrigger) -> Option<&'static str> {
    match trigger {
        DeployTrigger::Push
        | DeployTrigger::Tag
        | DeployTrigger::Manual
        | DeployTrigger::Api
        | DeployTrigger::Hook
        | DeployTrigger::Image
        | DeployTrigger::Config => Some("deploy"),
        DeployTrigger::Promote => Some("promote"),
        DeployTrigger::Rollback => Some("rollback"),
        DeployTrigger::Tenant => Some("rollout-wave"),
        DeployTrigger::AutoRollback | DeployTrigger::Restart | DeployTrigger::Preview => None,
    }
}

/// What a deployment triggered by `trigger` needs under `rule` at `now`.
#[must_use]
pub fn requirement(
    rule: &Rule,
    trigger: DeployTrigger,
    now: OffsetDateTime,
) -> ApprovalRequirement {
    let Some(action) = action_of(trigger) else {
        return ApprovalRequirement::none();
    };
    // A freeze holds every trigger it applies to, manual ones too (unlike deploy windows).
    if let Some(freeze) = rule.frozen_at(now) {
        return ApprovalRequirement {
            deny: Some(freeze.refusal()),
            ..ApprovalRequirement::none()
        };
    }
    if !rule.applies(action) {
        return ApprovalRequirement::none();
    }
    ApprovalRequirement {
        approvals: rule.required_approvals,
        eligible: if rule.approvers.is_empty() {
            json!({ "permission": "deployments:approve" })
        } else {
            json!({ "subjects": rule.approvers })
        },
        timeout: rule
            .timeout_hours
            .map(|h| Duration::from_secs(u64::from(h) * 3600)),
        deny: None,
        recent_auth_minutes: (rule.recent_auth_minutes > 0).then_some(rule.recent_auth_minutes),
        wait_minutes: (rule.wait_minutes > 0).then_some(rule.wait_minutes),
    }
}

// ── storage ─────────────────────────────────────────────────────────────────

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(ever_one_db::DbError::sql(e))
}

/// A stored rule with its bookkeeping.
#[derive(Debug, Clone, Serialize)]
pub struct Stored {
    /// The environment.
    pub environment_id: String,
    /// Its project.
    pub project_id: String,
    /// The rule.
    pub rule: Rule,
    /// Who changed it last.
    pub updated_by: String,
    /// When.
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

/// The rule of an environment.
///
/// # Errors
/// Storage failures; a stored rule that no longer reads (never written that way).
pub async fn get(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    environment: &str,
) -> Result<Option<Stored>, OneError> {
    let row = sqlx::query(
        "SELECT environment_id, project_id, rule, updated_by, updated_at FROM p_approvals.rules
          WHERE workspace_id = $1 AND environment_id = $2",
    )
    .bind(workspace.to_string())
    .bind(environment)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    row.map(|r| {
        let rule: Value = r.try_get("rule").map_err(pg)?;
        Ok(Stored {
            environment_id: r.try_get("environment_id").map_err(pg)?,
            project_id: r.try_get("project_id").map_err(pg)?,
            rule: serde_json::from_value(rule).map_err(OneError::internal)?,
            updated_by: r.try_get("updated_by").map_err(pg)?,
            updated_at: r.try_get("updated_at").map_err(pg)?,
        })
    })
    .transpose()
}

/// Writes an environment's rule (checked by the caller).
///
/// # Errors
/// Storage failures.
pub async fn put(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    environment: &str,
    project: &str,
    rule: &Rule,
    by: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_approvals.rules (workspace_id, environment_id, project_id, rule, updated_by)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (workspace_id, environment_id)
         DO UPDATE SET rule = EXCLUDED.rule, project_id = EXCLUDED.project_id,
                       updated_by = EXCLUDED.updated_by, updated_at = now()",
    )
    .bind(workspace.to_string())
    .bind(environment)
    .bind(project)
    .bind(serde_json::to_value(rule).map_err(OneError::internal)?)
    .bind(by)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Removes an environment's rule; whether there was one.
///
/// # Errors
/// Storage failures.
pub async fn delete(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    environment: &str,
) -> Result<bool, OneError> {
    let done = sqlx::query(
        "DELETE FROM p_approvals.rules WHERE workspace_id = $1 AND environment_id = $2",
    )
    .bind(workspace.to_string())
    .bind(environment)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::pipeline::DeployTrigger;
    use serde_json::json;
    use time::{Duration, OffsetDateTime};

    use super::{Rule, requirement};

    fn rule(value: serde_json::Value) -> Rule {
        let rule: Rule = serde_json::from_value(value).unwrap();
        rule.check().unwrap();
        rule
    }

    #[test]
    fn a_rule_asks_for_its_approvals_on_what_it_applies_to() {
        let now = OffsetDateTime::now_utc();
        let two = rule(json!({ "required_approvals": 2, "wait_minutes": 10,
                               "recent_auth_minutes": 15, "timeout_hours": 24 }));
        let deploy = requirement(&two, DeployTrigger::Manual, now);
        assert_eq!(deploy.approvals, 2);
        assert_eq!(deploy.wait_minutes, Some(10));
        assert_eq!(deploy.recent_auth_minutes, Some(15));
        assert_eq!(deploy.timeout, Some(std::time::Duration::from_hours(24)));
        assert_eq!(deploy.deny, None);
        assert_eq!(requirement(&two, DeployTrigger::Promote, now).approvals, 2);
        assert_eq!(
            requirement(&two, DeployTrigger::Rollback, now).approvals,
            0,
            "a rollback needs none by default"
        );
        assert_eq!(
            requirement(&two, DeployTrigger::AutoRollback, now).approvals,
            0
        );
        assert_eq!(requirement(&two, DeployTrigger::Restart, now).approvals, 0);
        let strict = rule(json!({ "required_approvals": 1, "rollback_without_approval": false }));
        assert_eq!(
            requirement(&strict, DeployTrigger::Rollback, now).approvals,
            1
        );
        let promote_only = rule(json!({ "required_approvals": 1, "applies_to": ["promote"] }));
        assert_eq!(
            requirement(&promote_only, DeployTrigger::Push, now).approvals,
            0
        );
    }

    #[test]
    fn a_freeze_refuses_every_trigger_inside_it() {
        let now = OffsetDateTime::now_utc();
        let frozen = rule(json!({ "freeze": [{
            "from": (now - Duration::hours(1)).format(&time::format_description::well_known::Rfc3339).unwrap(),
            "to": (now + Duration::hours(1)).format(&time::format_description::well_known::Rfc3339).unwrap(),
            "reason": "end of quarter"
        }] }));
        let answer = requirement(&frozen, DeployTrigger::Manual, now);
        assert!(answer.deny.unwrap().contains("end of quarter"));
        assert!(
            requirement(&frozen, DeployTrigger::Manual, now + Duration::hours(2))
                .deny
                .is_none()
        );
        assert!(
            requirement(&frozen, DeployTrigger::AutoRollback, now)
                .deny
                .is_none()
        );
    }

    #[test]
    fn bad_rules_are_refused() {
        for bad in [
            json!({ "required_approvals": 6 }),
            json!({ "wait_minutes": 1441 }),
            json!({ "timeout_hours": 0 }),
            json!({ "applies_to": ["launch"] }),
            json!({ "applies_to": [] }),
        ] {
            let parsed: Rule = serde_json::from_value(bad.clone()).unwrap();
            assert!(parsed.check().is_err(), "{bad}");
        }
        assert!(serde_json::from_value::<Rule>(json!({ "approvals": 1 })).is_err());
        assert!(
            serde_json::from_value::<Rule>(json!({ "approvers": [{ "service_account": "x" }] }))
                .is_err()
        );
    }
}
