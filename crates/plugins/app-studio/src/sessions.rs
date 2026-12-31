//! A session records a reviewed selection for a local folder. No work is
//! scheduled while it waits. Compute expiry at query time so a delayed sweep
//! cannot prolong access or consume a slot.
use ever_one_core::{Authorizer as _, OneError, Result, ordered_ulid};
use ever_one_db::DbError;
use ever_one_plugin_api::ActionContext;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;
use ulid::Ulid;

use crate::{Deps, MANAGE, actions};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct New {
    workspace_id: String,
    request_key: String,
    kind: String,
    template_id: String,
    name: String,
    digest: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Key {
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cancel {
    id: String,
    workspace_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Page {
    before: Option<String>,
}

fn pg(err: sqlx::Error) -> OneError {
    DbError::sql(err).into()
}

fn canonical(s: &str) -> bool {
    s.len() == 26 && s.parse::<Ulid>().is_ok_and(|value| value.to_string() == s)
}

fn check(id: &str) -> Result<()> {
    if !id.strip_prefix("crs_").is_some_and(canonical) {
        return Err(OneError::invalid("expected a creation session id"));
    }
    Ok(())
}

fn workspace(cx: &ActionContext, expected: &str) -> Result<()> {
    if cx.workspace.to_string() != expected {
        return Err(OneError::forbidden("check the active workspace"));
    }
    Ok(())
}

fn account(cx: &ActionContext) -> Result<String> {
    cx.principal
        .account()
        .map(|a| a.to_string())
        .ok_or_else(|| OneError::forbidden("sign in required"))
}

// A missing management grant narrows the query to the calling account.
// Never accept an author or workspace selector from a listing request.
async fn restrict(deps: &Deps, cx: &ActionContext) -> Result<Option<String>> {
    let owner = account(cx)?;
    Ok(deps
        .tenancy
        .authorize(&cx.principal, cx.workspace, MANAGE)
        .await
        .err()
        .map(|_| owner))
}

async fn audit(
    conn: &mut PgConnection,
    cx: &ActionContext,
    action: &'static str,
    id: &str,
    data: Value,
) -> Result<()> {
    ever_one_audit::record(
        conn,
        &ever_one_audit::Entry::new(&cx.principal, action)
            .in_workspace(cx.workspace)
            .target(format!("creation:{id}"))
            .data(data),
    )
    .await?;
    Ok(())
}

// Project only the fields of the template handoff. New private fields added
// to this table must never appear implicitly in an action or tool response.
const READ_PAGE:&str = "SELECT jsonb_build_object(
        'id', id, 'workspace_id',workspace_id,'author_id',author_id,'kind',kind,
        'template_id',template_id,'source',source,'limits',limits,'spent_usd',spent_usd,
        'status', CASE WHEN status='waiting' AND expires_at <= statement_timestamp() THEN 'expired' ELSE status END,
        'step', CASE WHEN status='waiting' AND expires_at <= statement_timestamp() THEN 'expired' ELSE step END,
        'created_at',created_at,'updated_at',updated_at,'expires_at',expires_at)
    FROM p_app_studio.sessions
    WHERE workspace_id=$1 AND ($2::text IS NULL OR author_id=$2)
      AND ($3::text IS NULL OR id=$3) AND ($4::text IS NULL OR id<$4)
    ORDER BY id DESC LIMIT 51";

async fn one(
    conn: &mut PgConnection,
    cx: &ActionContext,
    author: Option<String>,
    id: &str,
) -> Result<Value> {
    sqlx::query_scalar(READ_PAGE)
        .bind(cx.workspace.to_string())
        .bind(author)
        .bind(id)
        .bind(None::<String>)
        .fetch_optional(conn)
        .await
        .map_err(pg)?
        .ok_or_else(|| OneError::not_found("creation session"))
}

pub(super) async fn get(deps: &Deps, cx: &ActionContext, input: Key) -> Result<Value> {
    check(&input.id)?;
    let author = restrict(deps, cx).await?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    one(&mut conn, cx, author, &input.id).await
}

pub(super) async fn list(deps: &Deps, cx: &ActionContext, page: Page) -> Result<Value> {
    if let Some(id) = &page.before {
        check(id)?;
    }
    let mut rows: Vec<Value> = sqlx::query_scalar(READ_PAGE)
        .bind(cx.workspace.to_string())
        .bind(restrict(deps, cx).await?)
        .bind(None::<String>)
        .bind(page.before)
        .fetch_all(&deps.pool)
        .await
        .map_err(pg)?;
    let more = rows.len() > 50;
    rows.truncate(50);
    let next = rows.last().filter(|_| more).map(|row| &row["id"]);
    Ok(json!({"sessions":rows,"next":next}))
}

pub(super) async fn create(deps: &Deps, cx: &ActionContext, input: New) -> Result<Value> {
    workspace(cx, &input.workspace_id)?;
    let author = account(cx)?;
    if input.kind != "template" || !canonical(&input.request_key) {
        return Err(OneError::invalid(
            "use a template with a fresh ULID request key",
        ));
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    // Serialize the check and insert, including writers on other controllers.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('app-studio:' || $1::text,0))")
        .bind(&input.workspace_id)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    let existing:Option<String>=sqlx::query_scalar(
        "SELECT id FROM p_app_studio.sessions WHERE workspace_id=$1 AND author_id=$2 AND request_key=$3")
        .bind(&input.workspace_id).bind(&author).bind(&input.request_key)
        .fetch_optional(&mut *tx).await.map_err(pg)?;
    if let Some(id) = existing {
        let row = one(&mut tx, cx, Some(author), &id).await?;
        if row["template_id"] != input.template_id
            || row["source"]["name"] != input.name
            || row["source"]["digest"] != input.digest
        {
            return Err(OneError::Conflict(
                "that request key already identifies another selection".into(),
            ));
        }
        tx.commit().await.map_err(pg)?;
        return Ok(row);
    }
    let (own, total): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER(WHERE author_id=$2),count(*) FROM p_app_studio.sessions
         WHERE workspace_id=$1 AND status='waiting' AND expires_at>statement_timestamp()",
    )
    .bind(&input.workspace_id)
    .bind(&author)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    if own >= deps.settings.person_limit || total >= deps.settings.workspace_limit {
        return Err(OneError::TooMany(
            "cancel an unused creation session before starting another".into(),
        ));
    }
    let selection = actions::preview(&input.template_id, &input.name)?;
    if selection["digest"] != input.digest {
        return Err(OneError::Conflict(
            "preview this starter again before saving".into(),
        ));
    }
    let id = format!("crs_{}", ordered_ulid());
    sqlx::query(
        "INSERT INTO p_app_studio.sessions
        (id,workspace_id,author_id,request_key,kind,template_id,source,status,step)
        VALUES ($1,$2,$3,$4,'template',$5,$6,'waiting','starter_ready')",
    )
    .bind(&id)
    .bind(&input.workspace_id)
    .bind(&author)
    .bind(&input.request_key)
    .bind(&input.template_id)
    .bind(&selection)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    audit(
        &mut tx,
        cx,
        "app-studio.session_created",
        &id,
        json!({"template_id":input.template_id,"digest":input.digest}),
    )
    .await?;
    let row = one(&mut tx, cx, Some(author), &id).await?;
    tx.commit().await.map_err(pg)?;
    Ok(row)
}

pub(super) async fn cancel(deps: &Deps, cx: &ActionContext, input: Cancel) -> Result<Value> {
    workspace(cx, &input.workspace_id)?;
    check(&input.id)?;
    let author = restrict(deps, cx).await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let changed=sqlx::query(
        "UPDATE p_app_studio.sessions SET status='canceled',step='canceled',updated_at=statement_timestamp()
        WHERE workspace_id=$1 AND id=$2 AND ($3::text IS NULL OR author_id=$3)
        AND status='waiting' AND expires_at>statement_timestamp()")
        .bind(&input.workspace_id).bind(&input.id).bind(&author)
        .execute(&mut *tx).await.map_err(pg)?.rows_affected();
    if changed == 1 {
        audit(
            &mut tx,
            cx,
            "app-studio.session_canceled",
            &input.id,
            json!({}),
        )
        .await?;
    }
    let row = one(&mut tx, cx, author, &input.id).await?;
    tx.commit().await.map_err(pg)?;
    Ok(row)
}
