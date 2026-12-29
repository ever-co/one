//! Action approval requests (spec 044 / H23 decision 20): the [`ActionPolicy`] behind
//! `ActionApprovals`, people's decisions, and the sweep that expires requests and wakes waiting
//! programs.
//!
//! A request keeps the rule's answer at the moment it was asked (`required`, `approvers`,
//! `recent_auth_minutes`, `wait_minutes`), so a rule changed later does not move a request
//! already waiting. One request is open per subject and action; asking for another plan voids
//! it, so an approval never covers something nobody saw.

use async_trait::async_trait;
use ever_one_core::{OneError, PendingEvent, WorkspaceId};
use ever_one_db::{OutboxWriter, PgPool};
use ever_one_deploy_api::approvals::{ActionDecision, ActionPolicy, ActionQuery, WAKE};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use time::{Duration, OffsetDateTime};

use crate::rules::Subject;

/// Hours a request waits for its approvals when the rule names no timeout.
pub const DEFAULT_TIMEOUT_HOURS: u32 = 72;

/// The job that expires requests past their time and wakes programs whose wait is over.
pub const SWEEP_JOB: &str = "approvals.expire";

/// The event types this plugin publishes on `approvals:<workspace>`.
pub const EVENTS: [&str; 7] = [
    "approval.requested",
    "approval.approved",
    "approval.rejected",
    "approval.expired",
    "approval.voided",
    "approval.overridden",
    "approval.canceled",
];

/// The fields of those events subscribers see.
pub const EVENT_FIELDS: &[&str] = &[
    "id",
    "environment_id",
    "action",
    "subject",
    "state",
    "requested_by",
    "required",
];

pub(super) fn pg(e: sqlx::Error) -> OneError {
    OneError::from(ever_one_db::DbError::sql(e))
}

/// A request and the decisions on it.
#[derive(Debug, Clone, Serialize)]
pub struct Request {
    /// `apr_<ulid>`.
    pub id: String,
    /// The environment whose rule asked for it.
    pub environment_id: String,
    /// The action.
    pub action: String,
    /// What it acts on.
    pub subject: String,
    /// The plan approved.
    pub plan_hash: Option<String>,
    /// Who asked (`None`: the platform).
    pub requested_by: Option<String>,
    /// Why.
    pub reason: Option<String>,
    /// Approvals needed.
    pub required: i32,
    /// Who may approve (`[]`: holders of `deployments:approve` on the environment).
    pub approvers: Value,
    /// An approval counts only from a sign-in this recent.
    pub recent_auth_minutes: Option<i32>,
    /// Minutes between the last approval and the go-ahead.
    pub wait_minutes: Option<i32>,
    /// `pending`, `approved`, `rejected`, `expired`, `void` or `used`.
    pub state: String,
    /// When it stops waiting (or an approval stops counting).
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    /// When it was asked.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// When it was approved or rejected.
    #[serde(with = "time::serde::rfc3339::option")]
    pub decided_at: Option<OffsetDateTime>,
    /// Approved: when it may be used.
    #[serde(with = "time::serde::rfc3339::option")]
    pub ready_at: Option<OffsetDateTime>,
    /// Who overrode the approvals it waited for (decision 21), and why.
    pub overridden_by: Option<String>,
    /// The override's reason.
    pub override_reason: Option<String>,
    /// Who canceled it.
    pub canceled_by: Option<String>,
    /// The decisions.
    pub decisions: Vec<Decision>,
    #[serde(skip)]
    workspace_id: String,
    #[serde(skip)]
    program_id: Option<String>,
}

/// One person's decision.
#[derive(Debug, Clone, Serialize)]
pub struct Decision {
    /// The account.
    pub approver: String,
    /// `approve` or `reject`.
    pub decision: String,
    /// Their comment.
    pub comment: Option<String>,
    /// When.
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
}

const COLUMNS: &str = "id, workspace_id, environment_id, action, subject, plan_hash, requested_by,
     reason, program_id, required, approvers, recent_auth_minutes, wait_minutes, state,
     expires_at, created_at, decided_at, ready_at, overridden_by, override_reason, canceled_by";

fn request(r: &sqlx::postgres::PgRow) -> Result<Request, OneError> {
    Ok(Request {
        id: r.try_get("id").map_err(pg)?,
        workspace_id: r.try_get("workspace_id").map_err(pg)?,
        environment_id: r.try_get("environment_id").map_err(pg)?,
        action: r.try_get("action").map_err(pg)?,
        subject: r.try_get("subject").map_err(pg)?,
        plan_hash: r.try_get("plan_hash").map_err(pg)?,
        requested_by: r.try_get("requested_by").map_err(pg)?,
        reason: r.try_get("reason").map_err(pg)?,
        program_id: r.try_get("program_id").map_err(pg)?,
        required: r.try_get("required").map_err(pg)?,
        approvers: r.try_get("approvers").map_err(pg)?,
        recent_auth_minutes: r.try_get("recent_auth_minutes").map_err(pg)?,
        wait_minutes: r.try_get("wait_minutes").map_err(pg)?,
        state: r.try_get("state").map_err(pg)?,
        expires_at: r.try_get("expires_at").map_err(pg)?,
        created_at: r.try_get("created_at").map_err(pg)?,
        decided_at: r.try_get("decided_at").map_err(pg)?,
        ready_at: r.try_get("ready_at").map_err(pg)?,
        overridden_by: r.try_get("overridden_by").map_err(pg)?,
        override_reason: r.try_get("override_reason").map_err(pg)?,
        canceled_by: r.try_get("canceled_by").map_err(pg)?,
        decisions: Vec::new(),
    })
}

/// A request of `workspace` by id, locked for the caller's transaction when `lock`.
///
/// # Errors
/// Storage failures.
pub async fn get(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
    lock: bool,
) -> Result<Option<Request>, OneError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM p_approvals.requests WHERE workspace_id = $1 AND kind = 'environment.action' AND id = $2{}",
        if lock { " FOR UPDATE" } else { "" }
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(workspace.to_string())
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(pg)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let mut found = request(&row)?;
    found.decisions = decisions(conn, &found.id).await?;
    Ok(Some(found))
}

async fn decisions(conn: &mut PgConnection, id: &str) -> Result<Vec<Decision>, OneError> {
    let rows = sqlx::query(
        "SELECT approver, decision, comment, at FROM p_approvals.decisions
          WHERE request_id = $1 ORDER BY at",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(|r| {
            Ok(Decision {
                approver: r.try_get("approver").map_err(pg)?,
                decision: r.try_get("decision").map_err(pg)?,
                comment: r.try_get("comment").map_err(pg)?,
                at: r.try_get("at").map_err(pg)?,
            })
        })
        .collect()
}

/// The requests of `workspace` in `state` (any state when `None`), newest first, at most `limit`.
///
/// # Errors
/// Storage failures.
pub async fn list(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    state: Option<&str>,
    limit: i64,
) -> Result<Vec<Request>, OneError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM p_approvals.requests
          WHERE workspace_id = $1 AND kind = 'environment.action' AND ($2::text IS NULL OR state = $2)
          ORDER BY created_at DESC LIMIT $3"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(workspace.to_string())
        .bind(state)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await
        .map_err(pg)?;
    rows.iter().map(request).collect()
}

/// The open (pending or approved) request for a subject and action, locked.
async fn open(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    subject: &str,
    action: &str,
) -> Result<Option<Request>, OneError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM p_approvals.requests
          WHERE workspace_id = $1 AND kind = 'environment.action' AND subject = $2 AND action = $3
            AND state IN ('pending', 'approved')
          FOR UPDATE"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(workspace.to_string())
        .bind(subject)
        .bind(action)
        .fetch_optional(&mut *conn)
        .await
        .map_err(pg)?;
    row.as_ref().map(request).transpose()
}

/// Publishes `kind` for `r` on its workspace's approvals topic.
async fn announce(conn: &mut PgConnection, r: &Request, kind: &str) -> Result<(), OneError> {
    OutboxWriter::append(
        conn,
        &PendingEvent::new(
            format!("approvals:{}", r.workspace_id),
            kind,
            json!({
                "id": r.id,
                "environment_id": r.environment_id,
                "action": r.action,
                "subject": r.subject,
                "state": r.state,
                "requested_by": r.requested_by,
                "required": r.required,
            }),
        ),
    )
    .await
    .map(|_| ())
    .map_err(OneError::from)
}

/// Wakes the program waiting on `r`, if any, and records it.
async fn wake(
    conn: &mut PgConnection,
    programs: Option<&ever_one_programs::Starter>,
    r: &Request,
) -> Result<(), OneError> {
    let (Some(programs), Some(program)) = (programs, r.program_id.as_deref()) else {
        return Ok(());
    };
    let Ok(id) = ever_one_programs::ProgramId::parse(program) else {
        return Ok(());
    };
    programs.signal(conn, &id, WAKE).await?;
    sqlx::query("UPDATE p_approvals.requests SET signalled_at = now() WHERE id = $1")
        .bind(&r.id)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Moves `r` to `state` and announces it.
async fn set_state(conn: &mut PgConnection, r: &mut Request, state: &str) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_approvals.requests
            SET state = $2,
                decided_at = CASE WHEN $2 IN ('approved', 'rejected') THEN now() ELSE decided_at END,
                used_at = CASE WHEN $2 = 'used' THEN now() ELSE used_at END
          WHERE id = $1",
    )
    .bind(&r.id)
    .bind(state)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    state.clone_into(&mut r.state);
    let kind = match state {
        "approved" => Some("approval.approved"),
        "rejected" => Some("approval.rejected"),
        "expired" => Some("approval.expired"),
        "void" => Some("approval.voided"),
        "canceled" => Some("approval.canceled"),
        _ => None,
    };
    if let Some(kind) = kind {
        announce(conn, r, kind).await?;
    }
    Ok(())
}

fn ready(r: &Request, now: OffsetDateTime) -> bool {
    r.state == "approved" && r.ready_at.is_none_or(|at| at <= now) && r.expires_at > now
}

fn rejection(r: &Request) -> String {
    let comment = r
        .decisions
        .iter()
        .find(|d| d.decision == "reject")
        .and_then(|d| d.comment.clone())
        .unwrap_or_default();
    if comment.is_empty() {
        format!("approval request {} was rejected", r.id)
    } else {
        format!("approval request {} was rejected: {comment}", r.id)
    }
}

/// The provider of `ActionApprovals`.
pub(crate) struct Policy {
    pub(crate) pool: PgPool,
    pub(crate) programs: Option<ever_one_programs::Starter>,
}

#[async_trait]
impl ActionPolicy for Policy {
    async fn require(&self, q: &ActionQuery) -> Result<ActionDecision, OneError> {
        let mut tx = self.pool.begin().await.map_err(pg)?;
        let decision = require(&mut tx, self.programs.as_ref(), q).await?;
        tx.commit().await.map_err(pg)?;
        Ok(decision)
    }
}

/// What request `id` says to the program that waited on it, or `None` when it says nothing about
/// this query (another subject or action, or a plan that changed) and the query is asked anew.
async fn outcome(
    tx: &mut PgConnection,
    q: &ActionQuery,
    id: &str,
    now: OffsetDateTime,
) -> Result<Option<ActionDecision>, OneError> {
    let Some(mut r) = get(tx, q.workspace, id, true).await? else {
        return Ok(None);
    };
    if r.subject != q.subject || r.action != q.action {
        return Ok(None);
    }
    Ok(match r.state.as_str() {
        "approved" if r.plan_hash == q.plan_hash => {
            if ready(&r, now) {
                set_state(tx, &mut r, "used").await?;
                Some(ActionDecision::Allow)
            } else {
                Some(ActionDecision::Pending { request_id: r.id })
            }
        }
        "pending" if r.plan_hash == q.plan_hash => {
            Some(ActionDecision::Pending { request_id: r.id })
        }
        "rejected" => Some(ActionDecision::Deny {
            reason: rejection(&r),
        }),
        "expired" => {
            let before = if r.decided_at.is_some() {
                "used"
            } else {
                "approved"
            };
            Some(ActionDecision::Deny {
                reason: format!("approval request {} expired before it was {before}", r.id),
            })
        }
        // Another plan was asked for since: its outcome, not a new request, or two programs with
        // different plans for the same subject would void each other's forever.
        "void" => Some(ActionDecision::Deny {
            reason: format!(
                "approval request {} was replaced by a request for another plan",
                r.id
            ),
        }),
        "canceled" => Some(ActionDecision::Deny {
            reason: format!("approval request {} was canceled", r.id),
        }),
        // A step that runs again after it went ahead.
        "used" if r.plan_hash == q.plan_hash && r.program_id == q.program => {
            Some(ActionDecision::Allow)
        }
        _ => None,
    })
}

/// [`ActionPolicy::require`] in the caller's transaction.
async fn require(
    tx: &mut PgConnection,
    programs: Option<&ever_one_programs::Starter>,
    q: &ActionQuery,
) -> Result<ActionDecision, OneError> {
    let now = OffsetDateTime::now_utc();
    let Some(rule) = crate::overrides::rule_in_force(tx, q.workspace, &q.environment, now).await?
    else {
        return Ok(ActionDecision::Allow);
    };
    // A freeze refuses every action asked for, as it refuses every deployment, unless an admin
    // overrode it (decision 21).
    if let Some(freeze) = rule.frozen_at(now) {
        return Ok(ActionDecision::Deny {
            reason: freeze.refusal(),
        });
    }
    if !rule.holds(&q.action) {
        return Ok(ActionDecision::Allow);
    }
    // A woken program asks about the request it waited on.
    if let Some(id) = &q.request
        && let Some(decided) = outcome(tx, q, id, now).await?
    {
        return Ok(decided);
    }
    if let Some(mut r) = open(tx, q.workspace, &q.subject, &q.action).await? {
        if r.plan_hash == q.plan_hash {
            if ready(&r, now) {
                set_state(tx, &mut r, "used").await?;
                return Ok(ActionDecision::Allow);
            }
            return Ok(ActionDecision::Pending { request_id: r.id });
        }
        // Another plan: the open request no longer says what will be done.
        set_state(tx, &mut r, "void").await?;
        wake(tx, programs, &r).await?;
    }
    let id = format!("apr_{}", ulid::Ulid::new().to_string().to_lowercase());
    let timeout = rule.timeout_hours.unwrap_or(DEFAULT_TIMEOUT_HOURS);
    let created = sqlx::query(
        "INSERT INTO p_approvals.requests
             (id, workspace_id, environment_id, action, subject, plan_hash, requested_by, reason,
              program_id, required, approvers, recent_auth_minutes, wait_minutes, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
         ON CONFLICT DO NOTHING",
    )
    .bind(&id)
    .bind(q.workspace.to_string())
    .bind(&q.environment)
    .bind(&q.action)
    .bind(&q.subject)
    .bind(&q.plan_hash)
    .bind(q.actor.map(|a| a.to_string()))
    .bind(&q.reason)
    .bind(&q.program)
    .bind(i32::from(rule.required_approvals))
    .bind(serde_json::to_value(&rule.approvers).map_err(OneError::internal)?)
    .bind(
        (rule.recent_auth_minutes > 0)
            .then(|| i32::try_from(rule.recent_auth_minutes).unwrap_or(i32::MAX)),
    )
    .bind((rule.wait_minutes > 0).then(|| i32::try_from(rule.wait_minutes).unwrap_or(i32::MAX)))
    .bind(now + Duration::hours(i64::from(timeout)))
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    if created.rows_affected() == 0 {
        // Someone asked for the same subject and action at the same moment: theirs is the one.
        return match open(tx, q.workspace, &q.subject, &q.action).await? {
            Some(r) => Ok(ActionDecision::Pending { request_id: r.id }),
            None => Err(OneError::conflict(
                "the approval request changed while it was asked for; ask again",
            )),
        };
    }
    let r = get(tx, q.workspace, &id, false)
        .await?
        .ok_or_else(|| OneError::internal("the new approval request is missing"))?;
    announce(tx, &r, "approval.requested").await?;
    Ok(ActionDecision::Pending { request_id: id })
}

/// Who decides, as the HTTP layer or the deployments plugin resolved them.
pub(crate) struct Decider<'a> {
    /// Their account.
    pub(crate) account: String,
    /// They hold `deployments:approve` on the environment.
    pub(crate) holds_approve: bool,
    /// What the team knows of them.
    pub(crate) approver: &'a ever_one_tenancy::Approver,
    /// They act through an API key.
    pub(crate) by_key: bool,
}

/// Why a person may not decide on `r`, if they may not.
fn refusal(r: &Request, who: &Decider<'_>, now: OffsetDateTime) -> Option<OneError> {
    let named: Vec<Subject> = serde_json::from_value(r.approvers.clone()).unwrap_or_default();
    who_may_not(
        r.requested_by.as_deref(),
        &named,
        r.recent_auth_minutes.map(i64::from),
        who,
        now,
    )
    .map(OneError::Forbidden)
}

/// Why `who` may not decide (decision 18), for a request or a deployment alike: a
/// service account never does, nor whoever asked (`requested_by`); one of the rule's `named`
/// approvers does or, when it names none, a holder of `deployments:approve` on the environment;
/// with `recent_auth_minutes`, only from a session proven that recently, never a key.
pub(crate) fn who_may_not(
    requested_by: Option<&str>,
    named: &[Subject],
    recent_auth_minutes: Option<i64>,
    who: &Decider<'_>,
    now: OffsetDateTime,
) -> Option<String> {
    if !who.approver.person {
        return Some("service-account: a service account never approves".into());
    }
    if requested_by == Some(who.account.as_str()) {
        return Some("self-approval: you asked for this; someone else decides".into());
    }
    if named.is_empty() {
        if !who.holds_approve {
            return Some(
                "not-an-approver: deciding here needs `deployments:approve` on the environment"
                    .into(),
            );
        }
    } else if !named.iter().any(|s| match s {
        Subject::Account(id) => *id == who.account,
        Subject::Group(g) => who
            .approver
            .groups
            .iter()
            .any(|(id, name)| id == g || name == g),
    }) {
        return Some(
            "not-an-approver: the environment's rule names who approves, and you are not one of them"
                .into(),
        );
    }
    if let Some(minutes) = recent_auth_minutes {
        if who.by_key {
            return Some(
                "recent-sign-in: this needs a person who signed in recently, not a key".into(),
            );
        }
        let fresh = who
            .approver
            .proven_at
            .is_some_and(|at| now - at <= Duration::minutes(minutes));
        if !fresh {
            return Some(format!(
                "recent-sign-in: sign in again (within {minutes} minutes) to decide on this"
            ));
        }
    }
    None
}

/// Records a person's decision on request `id`, and moves it when it is decided.
///
/// # Errors
/// Not found; 409 when it is not pending or they decided already; 403 for whoever may not decide.
pub(crate) async fn decide(
    tx: &mut PgConnection,
    programs: Option<&ever_one_programs::Starter>,
    workspace: WorkspaceId,
    id: &str,
    who: &Decider<'_>,
    approve: bool,
    comment: Option<&str>,
) -> Result<Request, OneError> {
    if comment.is_some_and(|c| c.chars().count() > 1000) {
        return Err(OneError::invalid("a comment is at most 1,000 characters"));
    }
    let now = OffsetDateTime::now_utc();
    let mut r = get(tx, workspace, id, true)
        .await?
        .ok_or_else(|| OneError::not_found("approval request"))?;
    if r.state != "pending" || r.expires_at <= now {
        return Err(OneError::conflict(format!(
            "not-pending: the request is `{}`",
            if r.state == "pending" {
                "expired"
            } else {
                &r.state
            }
        )));
    }
    if let Some(refused) = refusal(&r, who, now) {
        return Err(refused);
    }
    let decision = if approve { "approve" } else { "reject" };
    let added = sqlx::query(
        "INSERT INTO p_approvals.decisions (request_id, approver, decision, comment)
         VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
    )
    .bind(&r.id)
    .bind(&who.account)
    .bind(decision)
    .bind(comment)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    if added.rows_affected() == 0 {
        return Err(OneError::conflict(
            "decided: you decided on this request already",
        ));
    }
    r.decisions = decisions(tx, &r.id).await?;
    if !approve {
        set_state(tx, &mut r, "rejected").await?;
        wake(tx, programs, &r).await?;
        return Ok(r);
    }
    let approvals = r
        .decisions
        .iter()
        .filter(|d| d.decision == "approve")
        .count();
    if approvals >= usize::try_from(r.required).unwrap_or(usize::MAX) {
        let wait = Duration::minutes(i64::from(r.wait_minutes.unwrap_or(0)));
        // An approval given in time stays usable for an hour after its wait, even when the wait
        // ends past the request's timeout.
        let ready_at = now + wait;
        let expires_at = r.expires_at.max(ready_at + Duration::hours(1));
        sqlx::query("UPDATE p_approvals.requests SET ready_at = $2, expires_at = $3 WHERE id = $1")
            .bind(&r.id)
            .bind(ready_at)
            .bind(expires_at)
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
        r.ready_at = Some(ready_at);
        r.expires_at = expires_at;
        set_state(tx, &mut r, "approved").await?;
        if wait.is_zero() {
            wake(tx, programs, &r).await?;
        }
    }
    Ok(r)
}

/// The shortest and longest reason an override gives (decision 21).
pub const OVERRIDE_REASON: std::ops::RangeInclusive<usize> = 20..=1000;

/// Checks an override's typed reason.
///
/// # Errors
/// Shorter than 20 characters, or longer than 1,000.
pub fn override_reason(reason: &str) -> Result<&str, OneError> {
    let reason = reason.trim();
    if OVERRIDE_REASON.contains(&reason.chars().count()) {
        Ok(reason)
    } else {
        Err(OneError::invalid(
            "an override says why in 20 to 1,000 characters",
        ))
    }
}

/// Cancels request `id`: whoever asked for it, or an admin of its environment (`may_manage`).
/// Its program is woken and refused.
///
/// # Errors
/// Not found; 409 when it is no longer open; 403 for anyone else.
pub(crate) async fn cancel(
    tx: &mut PgConnection,
    programs: Option<&ever_one_programs::Starter>,
    workspace: WorkspaceId,
    id: &str,
    account: &str,
    may_manage: bool,
) -> Result<Request, OneError> {
    let mut r = get(tx, workspace, id, true)
        .await?
        .ok_or_else(|| OneError::not_found("approval request"))?;
    if !matches!(r.state.as_str(), "pending" | "approved") {
        return Err(OneError::conflict(format!(
            "not-open: the request is `{}`",
            r.state
        )));
    }
    if r.requested_by.as_deref() != Some(account) && !may_manage {
        return Err(OneError::Forbidden(
            "not-yours: whoever asked for it, or an admin of the environment, cancels it".into(),
        ));
    }
    sqlx::query("UPDATE p_approvals.requests SET canceled_by = $2 WHERE id = $1")
        .bind(&r.id)
        .bind(account)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    r.canceled_by = Some(account.to_owned());
    set_state(tx, &mut r, "canceled").await?;
    wake(tx, programs, &r).await?;
    Ok(r)
}

/// Overrides the approvals request `id` waits for (decision 21): it is approved and may be used
/// at once, past any wait, with `reason` recorded. Its program is woken.
///
/// # Errors
/// Not found; 409 when it no longer waits.
pub(crate) async fn override_request(
    tx: &mut PgConnection,
    programs: Option<&ever_one_programs::Starter>,
    workspace: WorkspaceId,
    id: &str,
    account: &str,
    reason: &str,
) -> Result<Request, OneError> {
    let now = OffsetDateTime::now_utc();
    let mut r = get(tx, workspace, id, true)
        .await?
        .ok_or_else(|| OneError::not_found("approval request"))?;
    let waits = r.state == "pending" || (r.state == "approved" && !ready(&r, now));
    if !waits || r.expires_at <= now {
        return Err(OneError::conflict(format!(
            "not-waiting: the request is `{}`",
            if r.expires_at <= now && r.state == "pending" {
                "expired"
            } else {
                &r.state
            }
        )));
    }
    sqlx::query(
        "UPDATE p_approvals.requests
            SET state = 'approved', decided_at = coalesce(decided_at, now()), ready_at = now(),
                overridden_by = $2, override_reason = $3
          WHERE id = $1",
    )
    .bind(&r.id)
    .bind(account)
    .bind(reason)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    "approved".clone_into(&mut r.state);
    r.ready_at = Some(now);
    r.decided_at = r.decided_at.or(Some(now));
    r.overridden_by = Some(account.to_owned());
    r.override_reason = Some(reason.to_owned());
    announce(tx, &r, "approval.overridden").await?;
    wake(tx, programs, &r).await?;
    Ok(r)
}

/// One pass of the sweep: pending or approved requests past their time expire (their programs
/// are woken to fail), and programs whose approved request's wait is over are woken. Answers
/// how many requests it moved or woke.
///
/// # Errors
/// Storage failures.
pub async fn sweep(
    pool: &PgPool,
    programs: Option<&ever_one_programs::Starter>,
) -> Result<usize, OneError> {
    let mut tx = pool.begin().await.map_err(pg)?;
    let sql = format!(
        "SELECT {COLUMNS} FROM p_approvals.requests
          WHERE kind = 'environment.action' AND ((state IN ('pending', 'approved') AND expires_at <= now())
             OR (state = 'approved' AND ready_at <= now() AND signalled_at IS NULL
                 AND program_id IS NOT NULL))
          ORDER BY expires_at LIMIT 500 FOR UPDATE SKIP LOCKED"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_all(&mut *tx)
        .await
        .map_err(pg)?;
    let now = OffsetDateTime::now_utc();
    let mut moved = 0;
    for row in &rows {
        let mut r = request(row)?;
        if r.expires_at <= now {
            set_state(&mut tx, &mut r, "expired").await?;
        }
        wake(&mut tx, programs, &r).await?;
        moved += 1;
    }
    tx.commit().await.map_err(pg)?;
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use time::{Duration, OffsetDateTime};

    use super::{Decider, Request, refusal};

    fn pending(approvers: serde_json::Value, recent: Option<i32>) -> Request {
        let now = OffsetDateTime::now_utc();
        Request {
            id: "apr_1".into(),
            environment_id: "env_1".into(),
            action: "delete".into(),
            subject: "resource:res_1".into(),
            plan_hash: None,
            requested_by: Some("acc_requester".into()),
            reason: None,
            required: 1,
            approvers,
            recent_auth_minutes: recent,
            wait_minutes: None,
            state: "pending".into(),
            expires_at: now + Duration::hours(1),
            created_at: now,
            decided_at: None,
            ready_at: None,
            overridden_by: None,
            override_reason: None,
            canceled_by: None,
            decisions: Vec::new(),
            workspace_id: "ws_1".into(),
            program_id: None,
        }
    }

    fn person(
        groups: &[(&str, &str)],
        proven_minutes_ago: Option<i64>,
    ) -> ever_one_tenancy::Approver {
        ever_one_tenancy::Approver {
            person: true,
            groups: groups
                .iter()
                .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
                .collect(),
            proven_at: proven_minutes_ago.map(|m| OffsetDateTime::now_utc() - Duration::minutes(m)),
        }
    }

    fn says(r: &Request, who: &Decider<'_>) -> Option<String> {
        refusal(r, who, OffsetDateTime::now_utc()).map(|e| e.to_string())
    }

    #[test]
    fn who_may_decide() {
        let anyone = pending(json!([]), None);
        let me = person(&[], Some(1));
        let holder = Decider {
            account: "acc_a".into(),
            holds_approve: true,
            approver: &me,
            by_key: false,
        };
        assert_eq!(says(&anyone, &holder), None);
        let without = Decider {
            holds_approve: false,
            ..holder
        };
        assert!(says(&anyone, &without).unwrap().contains("not-an-approver"));

        let requester = Decider {
            account: "acc_requester".into(),
            holds_approve: true,
            approver: &me,
            by_key: false,
        };
        assert!(says(&anyone, &requester).unwrap().contains("self-approval"));

        let robot = ever_one_tenancy::Approver {
            person: false,
            ..person(&[], None)
        };
        let service = Decider {
            account: "acc_bot".into(),
            holds_approve: true,
            approver: &robot,
            by_key: true,
        };
        assert!(says(&anyone, &service).unwrap().contains("service-account"));
    }

    #[test]
    fn a_rule_that_names_approvers_reads_accounts_and_groups() {
        let named = pending(json!([{ "account": "acc_b" }, { "group": "sre" }]), None);
        let plain = person(&[], Some(1));
        let in_sre = person(&[("grp_1", "sre")], Some(1));
        let b = Decider {
            account: "acc_b".into(),
            holds_approve: false,
            approver: &plain,
            by_key: false,
        };
        assert_eq!(says(&named, &b), None);
        let c = Decider {
            account: "acc_c".into(),
            holds_approve: true,
            approver: &plain,
            by_key: false,
        };
        assert!(
            says(&named, &c).unwrap().contains("not-an-approver"),
            "holding the permission is not enough when the rule names people"
        );
        let c_in_sre = Decider {
            approver: &in_sre,
            ..c
        };
        assert_eq!(says(&named, &c_in_sre), None);
    }

    #[test]
    fn a_recent_sign_in_is_a_session_proven_within_the_minutes() {
        let recent = pending(json!([]), Some(15));
        let fresh = person(&[], Some(5));
        let stale = person(&[], Some(60));
        let ok = Decider {
            account: "acc_a".into(),
            holds_approve: true,
            approver: &fresh,
            by_key: false,
        };
        assert_eq!(says(&recent, &ok), None);
        let old = Decider {
            approver: &stale,
            ..ok
        };
        assert!(says(&recent, &old).unwrap().contains("recent-sign-in"));
        let key = Decider {
            approver: &fresh,
            by_key: true,
            ..old
        };
        assert!(says(&recent, &key).unwrap().contains("not a key"));
    }
}
