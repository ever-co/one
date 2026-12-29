//! New kinds in the existing H23 approval record. The original decision and
//! override paths cannot update these rows. A grant requires a decision for
//! the current version made through the browser route in this plugin.

use async_trait::async_trait;
use ever_one_approvals_api::{ApprovalKinds, Approvals, Consumption, Question, Rule, Ticket};
use ever_one_core::{OneError, PendingEvent, WorkspaceId};
use ever_one_db::OutboxWriter;
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, Postgres, Transaction};

use crate::requests::pg;

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub(super) struct Records {
    pub(super) pool: sqlx::PgPool,
    pub(super) kinds: ApprovalKinds,
    pub(super) programs: Option<ever_one_programs::Starter>,
}

#[derive(Serialize, sqlx::FromRow)]
pub(super) struct Review {
    pub(super) id: String,
    pub(super) version: i32,
    pub(super) payload_hash: String,
    pub(super) bound_to: String,
    pub(super) kind: String,
    pub(super) state: String,
    pub(super) environment_id: String,
    pub(super) subject: String,
    pub(super) title: String,
    pub(super) effect: String,
    pub(super) requested_by: Option<String>,
    pub(super) program_id: Option<String>,
    pub(super) payload: Value,
    pub(super) facts: Value,
    pub(super) claims: Value,
    #[serde(with = "time::serde::rfc3339")]
    pub(super) expires_at: time::OffsetDateTime,
    pub(super) changes_allowed: bool,
    #[serde(skip)]
    #[sqlx(rename = "review_permission")]
    pub(super) permission: String,
}

impl Review {
    fn ticket(&self) -> Ticket {
        Ticket {
            id: self.id.clone(),
            version: self.version,
            payload_hash: self.payload_hash.clone(),
        }
    }

    pub(super) fn question(&self, workspace: WorkspaceId) -> Result<Question, OneError> {
        Ok(Question {
            kind: self.kind.clone(),
            workspace,
            environment: self.environment_id.clone(),
            subject: self.subject.clone(),
            requester: self
                .requested_by
                .as_ref()
                .map(|id| id.parse())
                .transpose()
                .map_err(|_| OneError::invalid("invalid approval requester"))?,
            program: self.program_id.clone(),
            bound_to: self.bound_to.clone(),
            payload: self.payload.clone(),
            facts: self.facts.clone(),
            claims: self.claims.clone(),
        })
    }

    fn matches(&self, rule: &Rule) -> bool {
        self.permission == rule.permission
            && self.title == rule.title
            && self.changes_allowed == rule.changes
            && Some(self.effect.as_str()) == json!(rule.effect).as_str()
    }
}

/// Read the newest version, never an old payload with the current decision.
pub(super) async fn read(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
    lock: bool,
) -> Result<Review, OneError> {
    let query = format!(
        "SELECT r.id, r.version, r.payload_hash, r.bound_to, r.kind, r.state,
                r.environment_id, r.subject, r.title, r.effect, r.requested_by, r.program_id,
                r.review_permission, r.changes_allowed, r.expires_at, v.payload, v.claims, v.facts
           FROM p_approvals.requests r
           JOIN p_approvals.versions v ON v.request_id = r.id AND v.version = r.version
                AND v.payload_hash = r.payload_hash
          WHERE r.workspace_id = $1 AND r.id = $2 AND r.kind <> 'environment.action'
            AND r.session_only AND r.home IS NULL AND r.kind = r.action {}",
        if lock { "FOR UPDATE OF r" } else { "" }
    );
    sqlx::query_as(sqlx::AssertSqlSafe(query))
        .bind(workspace.to_string())
        .bind(id)
        .fetch_optional(conn)
        .await
        .map_err(pg)?
        .ok_or_else(|| OneError::not_found("approval request"))
}

async fn event(
    conn: &mut PgConnection,
    ws: WorkspaceId,
    review: &Review,
    state: &str,
) -> Result<(), OneError> {
    let kind = match state {
        "pending" => "approvals.asked",
        "approved" | "rejected" | "changes_requested" => "approvals.answered",
        _ => "approvals.ended",
    };
    OutboxWriter::append(
        conn,
        &PendingEvent::new(
            format!("approvals:{ws}"),
            kind,
            json!({
                "id":review.id, "version":review.version, "kind":review.kind, "state":state,
                "environment_id":review.environment_id
            }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    Ok(())
}

impl Records {
    async fn transition(
        &self,
        conn: &mut PgConnection,
        ws: WorkspaceId,
        review: &Review,
        state: &str,
    ) -> Result<(), OneError> {
        sqlx::query(
            "UPDATE p_approvals.requests SET state = $2,
                decided_at = CASE WHEN $2 IN ('approved','rejected','changes_requested') THEN now() ELSE decided_at END,
                used_at = CASE WHEN $2 = 'used' THEN now() ELSE used_at END
             WHERE id = $1")
            .bind(&review.id).bind(state).execute(&mut *conn).await.map_err(pg)?;
        event(conn, ws, review, state).await?;
        if state != "used"
            && let (Some(programs), Some(id)) = (&self.programs, &review.program_id)
            && let Ok(id) = ever_one_programs::ProgramId::parse(id)
        {
            programs
                .signal(conn, &id, ever_one_deploy_api::approvals::WAKE)
                .await?;
        }
        Ok(())
    }

    async fn existing(
        &self,
        conn: &mut PgConnection,
        q: &Question,
        hash: &str,
        rule: &Rule,
    ) -> Result<Option<Ticket>, OneError> {
        // Serialize the first insert as well as a replacement. A hash collision can
        // only serialize unrelated requests, never identify them.
        let key = json!([q.workspace, q.kind, q.subject]).to_string();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(key)
            .execute(&mut *conn)
            .await
            .map_err(pg)?;
        let id: Option<String> = sqlx::query_scalar(
            "SELECT id FROM p_approvals.requests
              WHERE workspace_id = $1 AND kind = $2 AND subject = $3
                AND state IN ('pending','changes_requested','approved')
              FOR UPDATE",
        )
        .bind(q.workspace.to_string())
        .bind(&q.kind)
        .bind(&q.subject)
        .fetch_optional(&mut *conn)
        .await
        .map_err(pg)?;
        if let Some(id) = id {
            let row = read(conn, q.workspace, &id, true).await?;
            if row.expires_at <= time::OffsetDateTime::now_utc() {
                self.transition(conn, q.workspace, &row, "expired").await?;
            } else if row.payload_hash == hash && row.bound_to == q.bound_to && row.matches(rule) {
                return Ok(Some(row.ticket()));
            } else {
                self.transition(conn, q.workspace, &row, "void").await?;
            }
        }
        Ok(None)
    }
}

async fn version(conn: &mut PgConnection, ticket: &Ticket, q: &Question) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_approvals.versions
        (request_id, version, payload_hash, payload, facts, claims) VALUES ($1,$2,$3,$4,$5,$6)",
    )
    .bind(&ticket.id)
    .bind(ticket.version)
    .bind(&ticket.payload_hash)
    .bind(&q.payload)
    .bind(&q.facts)
    .bind(&q.claims)
    .execute(conn)
    .await
    .map_err(pg)?;
    Ok(())
}

#[async_trait]
impl Approvals for Records {
    async fn open(&self, q: &Question) -> Result<Ticket, OneError> {
        let mut tx = self.pool.begin().await.map_err(pg)?;
        let ticket = self.ask(&mut tx, q).await?;
        tx.commit().await.map_err(pg)?;
        Ok(ticket)
    }

    async fn approved(&self, ticket: &Ticket, q: &Question) -> Result<bool, OneError> {
        let mut tx = self.pool.begin().await.map_err(pg)?;
        let result = self.evaluate(&mut tx, ticket, q, false).await?;
        tx.commit().await.map_err(pg)?;
        Ok(result == Consumption::Granted)
    }

    async fn claim(&self, ticket: &Ticket, q: &Question) -> Result<Consumption, OneError> {
        let mut tx = self.pool.begin().await.map_err(pg)?;
        let outcome = self.consume(&mut tx, ticket, q).await?;
        tx.commit().await.map_err(pg)?;
        Ok(outcome)
    }

    async fn ask(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        q: &Question,
    ) -> Result<Ticket, OneError> {
        let rule = self.kinds.review(q)?;
        let hash = q.hash()?;
        if let Some(ticket) = self.existing(tx, q, &hash, &rule).await? {
            return Ok(ticket);
        }
        let ticket = Ticket {
            id: format!("apr_{}", ulid::Ulid::new().to_string().to_lowercase()),
            version: 1,
            payload_hash: hash,
        };
        let requester = q.requester.map(|id| id.to_string());
        sqlx::query(
            "INSERT INTO p_approvals.requests
            (id,workspace_id,environment_id,kind,action,subject,requested_by,program_id,
             required,expires_at,session_only,payload_hash,bound_to,review_permission,
             title,effect,changes_allowed,asker_kind,asker_id)
            VALUES ($1,$2,$3,$4,$4,$5,$6,$7,1,now()+interval '72 hours',true,$8,$9,$10,
                    $11,$12,$13,$14,$15)",
        )
        .bind(&ticket.id)
        .bind(q.workspace.to_string())
        .bind(&q.environment)
        .bind(&q.kind)
        .bind(&q.subject)
        .bind(&requester)
        .bind(&q.program)
        .bind(&ticket.payload_hash)
        .bind(&q.bound_to)
        .bind(rule.permission)
        .bind(rule.title)
        .bind(json!(rule.effect).as_str().map(str::to_owned))
        .bind(rule.changes)
        .bind(if requester.is_some() {
            "person"
        } else {
            "platform"
        })
        .bind(requester.as_ref().or(q.program.as_ref()))
        .execute(&mut **tx)
        .await
        .map_err(pg)?;
        version(tx, &ticket, q).await?;
        let row = read(tx, q.workspace, &ticket.id, false).await?;
        event(tx, q.workspace, &row, "pending").await?;
        Ok(ticket)
    }

    async fn revise(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        ticket: &Ticket,
        q: &Question,
    ) -> Result<Ticket, OneError> {
        let rule = self.kinds.review(q)?;
        let r = read(tx, q.workspace, &ticket.id, true).await?;
        let hash = q.hash()?;
        if ticket != &r.ticket()
            || r.state != "changes_requested"
            || !rule.changes
            || r.expires_at <= time::OffsetDateTime::now_utc()
            || q.kind != r.kind
            || q.subject != r.subject
            || q.environment != r.environment_id
            || q.bound_to != r.bound_to
            || r.requested_by != q.requester.map(|id| id.to_string())
            || r.program_id != q.program
            || hash == r.payload_hash
            || r.question(q.workspace)?.hash()? != r.payload_hash
        {
            return Err(OneError::conflict(
                "review is stale or does not allow this revision",
            ));
        }
        let next = Ticket {
            id: r.id,
            version: r
                .version
                .checked_add(1)
                .ok_or_else(|| OneError::conflict("version exhausted"))?,
            payload_hash: hash,
        };
        version(tx, &next, q).await?;
        sqlx::query(
            "UPDATE p_approvals.requests SET state='pending', version=$2, payload_hash=$3,
            review_permission=$4, title=$5, effect=$6, changes_allowed=$7,
            decided_at=NULL, signalled_at=NULL WHERE id=$1",
        )
        .bind(&next.id)
        .bind(next.version)
        .bind(&next.payload_hash)
        .bind(rule.permission)
        .bind(rule.title)
        .bind(json!(rule.effect).as_str().map(str::to_owned))
        .bind(rule.changes)
        .execute(&mut **tx)
        .await
        .map_err(pg)?;
        let updated = read(tx, q.workspace, &next.id, false).await?;
        event(tx, q.workspace, &updated, "pending").await?;
        Ok(next)
    }

    async fn consume(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        ticket: &Ticket,
        q: &Question,
    ) -> Result<Consumption, OneError> {
        self.evaluate(tx, ticket, q, true).await
    }
}

impl Records {
    async fn evaluate(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        ticket: &Ticket,
        q: &Question,
        consume: bool,
    ) -> Result<Consumption, OneError> {
        let rule = self.kinds.review(q)?;
        let r = read(tx, q.workspace, &ticket.id, consume).await?;
        if r.state != "approved"
            || r.kind != q.kind
            || r.subject != q.subject
            || r.environment_id != q.environment
            || r.version != ticket.version
        {
            return Ok(Consumption::Denied);
        }
        if r.expires_at <= time::OffsetDateTime::now_utc() {
            if consume {
                self.transition(tx, q.workspace, &r, "expired").await?;
            }
            return Ok(Consumption::Denied);
        }
        if r.payload_hash != ticket.payload_hash
            || r.payload_hash != q.hash()?
            || r.question(q.workspace)?.hash()? != r.payload_hash
            || r.bound_to != q.bound_to
            || !r.matches(&rule)
        {
            if consume {
                self.transition(tx, q.workspace, &r, "void").await?;
            }
            return Ok(Consumption::Denied);
        }
        let valid: bool = sqlx::query_scalar(
            "SELECT EXISTS (
            SELECT 1 FROM p_approvals.decisions
             WHERE request_id = $1 AND version = $2 AND decision = 'approve'
               AND browser_verified AND approver IS DISTINCT FROM $3)",
        )
        .bind(&r.id)
        .bind(r.version)
        .bind(&r.requested_by)
        .fetch_one(&mut **tx)
        .await
        .map_err(pg)?;
        if !valid {
            return Ok(Consumption::Denied);
        }
        if consume {
            self.transition(tx, q.workspace, &r, "used").await?;
        }
        Ok(Consumption::Granted)
    }
}

pub(super) const EVENT_FIELDS: &[&str] = &["id", "version", "kind", "state", "environment_id"];

impl Records {
    pub(super) async fn expire(&self, pool: &sqlx::PgPool) -> Result<(), OneError> {
        let mut tx = pool.begin().await.map_err(pg)?;
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT workspace_id, id FROM p_approvals.requests
              WHERE kind <> 'environment.action' AND session_only AND home IS NULL
                AND state IN ('pending','changes_requested','approved') AND expires_at <= now()
              ORDER BY expires_at LIMIT 500 FOR UPDATE SKIP LOCKED",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(pg)?;
        for (workspace, id) in rows {
            let ws = workspace
                .parse()
                .map_err(|_| OneError::invalid("invalid workspace"))?;
            let review = read(&mut tx, ws, &id, true).await?;
            self.transition(&mut tx, ws, &review, "expired").await?;
        }
        tx.commit().await.map_err(pg)
    }
}

#[derive(serde::Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct Answer {
    pub(super) version: i32,
    pub(super) payload_hash: String,
    pub(super) bound_to: String,
    pub(super) decision: String,
    #[serde(default)]
    pub(super) comment: Option<String>,
}

pub(super) struct Reviewer<'a> {
    pub(super) principal: &'a ever_one_core::Principal,
    pub(super) permission: &'a str,
    pub(super) person: bool,
}

impl Records {
    pub(super) async fn answer(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        ws: WorkspaceId,
        id: &str,
        who: &Reviewer<'_>,
        body: &Answer,
    ) -> Result<Review, OneError> {
        let r = read(tx, ws, id, true).await?;
        let q = r.question(ws)?;
        let rule = self.kinds.review(&q)?;
        let account = who
            .principal
            .account()
            .ok_or_else(|| OneError::Forbidden("sign in to review".into()))?;
        if !who.person
            || !who.principal.is_browser()
            || q.requester == Some(account)
            || who.permission != rule.permission
            || !r.matches(&rule)
        {
            return Err(OneError::Forbidden(
                "a different person with the required permission must sign in to review".into(),
            ));
        }
        if r.state != "pending"
            || r.expires_at <= time::OffsetDateTime::now_utc()
            || r.version != body.version
            || r.payload_hash != body.payload_hash
            || r.bound_to != body.bound_to
            || r.payload_hash != q.hash()?
        {
            return Err(OneError::conflict("review the current pending version"));
        }
        let comment = body
            .comment
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty());
        if comment.is_some_and(|c| c.chars().count() > 1000) {
            return Err(OneError::invalid("a comment is at most 1,000 characters"));
        }
        let state = match body.decision.as_str() {
            "approve" => "approved",
            "reject" => "rejected",
            "changes" if r.changes_allowed && comment.is_some() => "changes_requested",
            _ => return Err(OneError::invalid("invalid decision or missing explanation")),
        };
        sqlx::query(
            "INSERT INTO p_approvals.decisions
            (request_id,version,approver,decision,comment,browser_verified)
            VALUES ($1,$2,$3,$4,$5,true)",
        )
        .bind(id)
        .bind(r.version)
        .bind(account.to_string())
        .bind(&body.decision)
        .bind(comment)
        .execute(&mut **tx)
        .await
        .map_err(pg)?;
        self.transition(tx, ws, &r, state).await?;
        read(tx, ws, id, false).await
    }
}
