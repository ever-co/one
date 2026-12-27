//! The Inference control API routes spec 017 makes real (IG §3.2): instance registration and
//! deregistration, activity, budget overrides, kill switches, usage, the hourly feed, statements,
//! health and events. Capture is not built yet (`501`).

use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ever_one_audit::Entry;
use ever_one_core::Principal;
use ever_one_platform_api::ids::{mint, request_hash, valid_id};
use ever_one_platform_api::inference::{
    ActivityBatch, BudgetOverride, InferenceClientPolicy, InferenceHealth, InferenceTenantPolicy,
    InstanceRegistration, KillCreated, KillRequest, ModelProviderHealth, RegistrationResult,
    UsageHourlyPage, UsageRow,
};
use ever_one_platform_api::provisioner::EventPage;
use ever_one_platform_api::server::{Caller, IdempotencyKey, Subject, json, parse_body};
use ever_one_platform_api::{Code, Problem};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, Row as _};
use time::OffsetDateTime;

use crate::api::{Scope, Svc, decode, no_tenant, read_layer, tenant_exists};
use crate::resolve::{self, CLASSES, Catalog, Instance, Layers};
use crate::store::{self, Cursor};
use crate::{Outcome, Service, tokens};

/// The runtimes of IG §3.1.
const RUNTIMES: [&str; 5] = ["claude-code", "codex", "openclaw", "openhands", "ever-zero"];
/// The cost centres of IG §3.3.
const COST_CENTRES: [&str; 4] = ["production", "trial", "eval", "e2e"];
/// `on_exhausted`.
const ON_EXHAUSTED: [&str; 3] = ["pause_task", "downgrade_class", "continue"];

fn no_instance(instance: &str) -> Problem {
    Problem::not_found(format!(
        "no instance `{instance}` registered by this caller"
    ))
}

async fn audit(
    conn: &mut PgConnection,
    action: &str,
    target: String,
    data: Value,
) -> Result<(), Problem> {
    let entry = Entry::new(&Principal::System, action)
        .target(target)
        .data(data);
    ever_one_audit::record(conn, &entry)
        .await
        .map(|_| ())
        .map_err(|error| {
            tracing::error!(%error, "inference-gateway: audit");
            Problem::internal()
        })
}

fn short(name: &str, value: &str, max: usize) -> Result<(), Problem> {
    if value.is_empty() || value.len() > max || value.chars().any(char::is_control) {
        return Err(Problem::invalid(format!(
            "{name} must be 1–{max} printable characters"
        )));
    }
    Ok(())
}

/// Registration's request rules, checked before the idempotency key (spec 014 decision 9).
fn registration_body(instance: &str, body: &Bytes) -> Result<InstanceRegistration, Problem> {
    let r: InstanceRegistration = parse_body(body)?;
    if !valid_id(instance) || !valid_id(&r.tenant_id) || !valid_id(&r.client_id) {
        return Err(Problem::invalid(
            "instance_id, tenant_id and client_id must match [A-Za-z0-9._-]{1,64}",
        ));
    }
    if r.group_id.as_deref().is_some_and(|g| !valid_id(g)) {
        return Err(Problem::invalid("group_id must match [A-Za-z0-9._-]{1,64}"));
    }
    if !RUNTIMES.contains(&r.runtime.as_str()) {
        return Err(Problem::invalid(
            "runtime is claude-code, codex, openclaw, openhands or ever-zero",
        ));
    }
    if !COST_CENTRES.contains(&r.cost_centre.as_str()) {
        return Err(Problem::invalid(
            "cost_centre is production, trial, eval or e2e",
        ));
    }
    if r.labels.len() > 16 {
        return Err(Problem::invalid("at most 16 labels"));
    }
    for (k, v) in &r.labels {
        short("a label key", k, 64)?;
        if k.contains('=') {
            return Err(Problem::invalid("a label key cannot contain `=`"));
        }
        short("a label value", v, 256)?;
    }
    let b = &r.budget;
    if b.usd_per_working_hour <= Decimal::ZERO {
        return Err(Problem::invalid(
            "budget.usd_per_working_hour must be positive",
        ));
    }
    if b.warn_ratio <= Decimal::ZERO || b.warn_ratio > Decimal::ONE {
        return Err(Problem::invalid("budget.warn_ratio is in (0, 1]"));
    }
    if !ON_EXHAUSTED.contains(&b.on_exhausted.as_str()) {
        return Err(Problem::invalid(
            "budget.on_exhausted is pause_task, downgrade_class or continue",
        ));
    }
    if r.monthly_cap_usd.is_some_and(|c| c.is_sign_negative()) {
        return Err(Problem::invalid("monthly_cap_usd cannot be negative"));
    }
    if r.models.is_empty() {
        return Err(
            Problem::new(Code::ClassUnusable, "the release names no task class").reason("no_class"),
        );
    }
    for (class, models) in &r.models {
        if !CLASSES.contains(&class.as_str()) {
            return Err(Problem::invalid(format!(
                "task class `{class}` is not plan, code, review, cheap or chat"
            )));
        }
        if models.fallbacks.len() > 2 {
            return Err(Problem::invalid(format!(
                "class `{class}`: at most 2 fallbacks (IG §4.2)"
            )));
        }
        for m in std::iter::once(&models.primary).chain(&models.fallbacks) {
            if resolve::provider_of(m).is_none()
                || m.len() > 128
                || m.chars().any(char::is_whitespace)
            {
                return Err(Problem::invalid(format!(
                    "class `{class}`: `{m}` is not provider/model"
                )));
            }
        }
    }
    if let Some(bad) = r
        .runtime_providers_callable
        .iter()
        .find(|p| p.is_empty() || p.len() > 32)
    {
        return Err(Problem::invalid(format!(
            "runtime_providers_callable: `{bad}`"
        )));
    }
    Ok(r)
}

/// `PUT /control/v1/instances/{instance_id}` (spec 017 decisions 7, 10).
pub(crate) async fn register(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    Subject(subject): Subject,
    Path(instance): Path<String>,
    body: Bytes,
) -> Response {
    let registration = match registration_body(&instance, &body) {
        Ok(r) => r,
        Err(problem) => return problem.into_response(),
    };
    let hash = request_hash("PUT", &format!("/control/v1/instances/{instance}"), &body);
    let caller = c.caller.clone();
    let service = svc.clone();
    svc.idempotent(
        &c.caller,
        &key,
        &hash,
        Box::new(move |conn| {
            Box::pin(async move {
                register_op(
                    &service,
                    conn,
                    &caller,
                    &instance,
                    registration,
                    subject.as_deref(),
                )
                .await
            })
        }),
    )
    .await
}

#[allow(clippy::too_many_lines, reason = "one registration, step by step")]
async fn register_op(
    svc: &Service,
    conn: &mut PgConnection,
    caller: &str,
    instance: &str,
    r: InstanceRegistration,
    subject: Option<&str>,
) -> Outcome {
    let db = |e: sqlx::Error| Service::db(&e);
    if !tenant_exists(conn, caller, &r.tenant_id).await? {
        return Err(no_tenant(&r.tenant_id));
    }
    // One registration of an instance id at a time, whichever caller sends it (held to the commit;
    // an advisory lock takes no transaction id).
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 18))")
        .bind(format!("inference-gateway instance\n{instance}"))
        .execute(&mut *conn)
        .await
        .map_err(db)?;
    if let Some((owner, _)) = store::owner(conn, instance).await.map_err(db)?
        && owner != caller
    {
        return Err(Problem::new(
            Code::Conflict,
            "the instance is registered by another caller",
        )
        .reason("instance_taken"));
    }
    // An instance's tenancy is fixed: usage rows and statements are keyed by it.
    let existing: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT tenant_id, client_id, group_id FROM p_inference_gateway.instances
          WHERE instance_id = $1 AND deregistered_at IS NULL",
    )
    .bind(instance)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db)?;
    if let Some((tenant, client, group)) = existing
        && (tenant != r.tenant_id || client != r.client_id || group != r.group_id)
    {
        return Err(Problem::new(
            Code::Conflict,
            "a registered instance keeps its tenant, client and group; deregister it and register a new instance",
        )
        .reason("tenancy_fixed"));
    }
    let (tenant_policy, version) =
        match read_layer(conn, caller, &r.tenant_id, Scope::Tenant, "").await? {
            Some((policy, version, _)) => (Some(decode::<InferenceTenantPolicy>(policy)?), version),
            None => (None, 0),
        };
    let client_policy =
        match read_layer(conn, caller, &r.tenant_id, Scope::Client, &r.client_id).await? {
            Some((policy, _, _)) => Some(decode::<InferenceClientPolicy>(policy)?),
            None => None,
        };
    let none = std::collections::BTreeSet::new();
    let catalog = Catalog {
        providers: &svc.settings.model_providers,
        prices: &svc.prices,
        platform: &svc.settings.platform,
        killed_providers: &none,
        now: OffsetDateTime::now_utc(),
    };
    let layers = Layers {
        tenant: tenant_policy.as_ref(),
        client: client_policy.as_ref(),
    };
    let inst = Instance {
        classes: &r.models,
        runtime_providers_callable: &r.runtime_providers_callable,
    };
    if let Err((class, why)) = resolve::check_classes(&catalog, &layers, &inst) {
        return Err(Problem::new(
            Code::ClassUnusable,
            format!(
                "task class `{class}` has no usable model for this instance ({})",
                why.as_str()
            ),
        )
        .reason(why.as_str()));
    }
    let Some(sink) = svc.sink.clone() else {
        return Err(Problem::new(
            Code::Unsupported,
            "this gateway has no token sink configured (spec 017 decision 11): it cannot deliver an instance token",
        ));
    };
    // Only reads so far: the transaction has no id while the sink is written (decision 10).
    let margin = i64::try_from(svc.settings.token_ttl_s - svc.settings.rotate_after_s).unwrap_or(0);
    let minted = if store::has_live_token(conn, instance, margin)
        .await
        .map_err(db)?
    {
        None
    } else {
        let token = tokens::mint();
        let expires = OffsetDateTime::now_utc()
            + time::Duration::seconds(i64::try_from(svc.settings.token_ttl_s).unwrap_or(i64::MAX));
        sink.write(instance, &token, expires)
            .await
            .map_err(|error| {
                tracing::warn!(instance, error, "inference-gateway: the token sink refused");
                Problem::new(
                    Code::ProviderUnavailable,
                    "the secrets backend did not take the instance token; retry",
                )
            })?;
        Some((tokens::hash(&token), expires))
    };
    let written = sqlx::query(
        "INSERT INTO p_inference_gateway.instances (instance_id, caller, tenant_id, client_id, group_id,
             labels, managed, runtime, cost_centre, models, budget, monthly_cap_usd,
             runtime_providers_callable, policy_version)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
         ON CONFLICT (instance_id) DO UPDATE SET tenant_id = EXCLUDED.tenant_id,
             client_id = EXCLUDED.client_id, group_id = EXCLUDED.group_id, labels = EXCLUDED.labels,
             managed = EXCLUDED.managed, runtime = EXCLUDED.runtime, cost_centre = EXCLUDED.cost_centre,
             models = EXCLUDED.models, budget = EXCLUDED.budget, monthly_cap_usd = EXCLUDED.monthly_cap_usd,
             runtime_providers_callable = EXCLUDED.runtime_providers_callable,
             policy_version = EXCLUDED.policy_version, updated_at = now(), deregistered_at = NULL
           WHERE p_inference_gateway.instances.caller = EXCLUDED.caller",
    )
    .bind(instance)
    .bind(caller)
    .bind(&r.tenant_id)
    .bind(&r.client_id)
    .bind(&r.group_id)
    .bind(serde_json::to_value(&r.labels).unwrap_or_default())
    .bind(r.managed)
    .bind(&r.runtime)
    .bind(&r.cost_centre)
    .bind(serde_json::to_value(&r.models).unwrap_or_default())
    .bind(serde_json::to_value(&r.budget).unwrap_or_default())
    .bind(r.monthly_cap_usd)
    .bind(&r.runtime_providers_callable)
    .bind(i64::try_from(version).unwrap_or_default())
    .execute(&mut *conn)
    .await
    .map_err(db)?;
    if written.rows_affected() == 0 {
        return Err(Problem::new(
            Code::Conflict,
            "the instance is registered by another caller",
        )
        .reason("instance_taken"));
    }
    if let Some((hash, expires)) = &minted {
        store::insert_token(conn, instance, hash, *expires)
            .await
            .map_err(db)?;
    }
    audit(
        conn,
        "inference-gateway.instance_registered",
        format!("{caller}/{instance}"),
        json!({ "caller": caller, "tenant_id": r.tenant_id, "instance_id": instance, "managed": r.managed,
                "runtime": r.runtime, "subject": subject, "token_minted": minted.is_some() }),
    )
    .await?;
    Ok((
        StatusCode::OK,
        serde_json::to_value(RegistrationResult {
            token_kv_path: tokens::kv_path(instance),
            policy_version: version,
        })
        .map_err(|_| Problem::internal())?,
    ))
}

/// `DELETE /control/v1/instances/{instance_id}`: revoke every token, keep usage (IG §3.2).
pub(crate) async fn deregister(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    Subject(subject): Subject,
    Path(instance): Path<String>,
) -> Response {
    let hash = request_hash("DELETE", &format!("/control/v1/instances/{instance}"), b"");
    let caller = c.caller.clone();
    let service = svc.clone();
    svc.idempotent(
        &c.caller,
        &key,
        &hash,
        Box::new(move |conn| {
            Box::pin(async move {
                let db = |e: sqlx::Error| Service::db(&e);
                match store::owner(conn, &instance).await.map_err(db)? {
                    Some((owner, true)) if owner == caller => {}
                    _ => return Err(no_instance(&instance)),
                }
                // Before any write: the sink call holds no transaction id.
                if let Some(sink) = &service.sink
                    && let Err(error) = sink.delete(&instance).await
                {
                    tracing::warn!(instance, error, "inference-gateway: the token item was not deleted (its tokens are revoked)");
                }
                sqlx::query("UPDATE p_inference_gateway.instances SET deregistered_at = now() WHERE instance_id = $1")
                    .bind(&instance)
                    .execute(&mut *conn)
                    .await
                    .map_err(db)?;
                sqlx::query("UPDATE p_inference_gateway.tokens SET revoked_at = now() WHERE instance_id = $1 AND revoked_at IS NULL")
                    .bind(&instance)
                    .execute(&mut *conn)
                    .await
                    .map_err(db)?;
                audit(
                    conn,
                    "inference-gateway.instance_deregistered",
                    format!("{caller}/{instance}"),
                    json!({ "caller": caller, "instance_id": instance, "subject": subject }),
                )
                .await?;
                Ok((StatusCode::NO_CONTENT, Value::Null))
            })
        }),
    )
    .await
}

/// `POST /control/v1/activity` (decision 13).
pub(crate) async fn activity(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    body: Bytes,
) -> Response {
    let batch: ActivityBatch = match parse_body(&body) {
        Ok(b) => b,
        Err(problem) => return problem.into_response(),
    };
    if batch.events.len() > 1000 {
        return Problem::invalid("at most 1000 events per batch").into_response();
    }
    if let Some(bad) = batch.events.iter().find(|e| {
        !matches!(e.state.as_str(), "working" | "waiting" | "paused")
            || e.hour_bucket.is_empty()
            || e.hour_bucket.len() > 64
    }) {
        return Problem::invalid(format!(
            "event for `{}`: state is working, waiting or paused and hour_bucket 1–64 characters",
            bad.instance_id
        ))
        .into_response();
    }
    let hash = request_hash("POST", "/control/v1/activity", &body);
    let caller = c.caller.clone();
    svc.idempotent(
        &c.caller,
        &key,
        &hash,
        Box::new(move |conn| {
            Box::pin(async move {
                let db = |e: sqlx::Error| Service::db(&e);
                for e in &batch.events {
                    match store::owner(conn, &e.instance_id).await.map_err(db)? {
                        Some((owner, true)) if owner == caller => {}
                        _ => return Err(no_instance(&e.instance_id)),
                    }
                    sqlx::query(
                        "INSERT INTO p_inference_gateway.activity (instance_id, state, at, hour_bucket)
                         VALUES ($1, $2, $3, $4)
                         ON CONFLICT (instance_id) DO UPDATE SET state = EXCLUDED.state, at = EXCLUDED.at,
                             hour_bucket = EXCLUDED.hour_bucket
                           WHERE p_inference_gateway.activity.at <= EXCLUDED.at",
                    )
                    .bind(&e.instance_id)
                    .bind(&e.state)
                    .bind(e.at)
                    .bind(&e.hour_bucket)
                    .execute(&mut *conn)
                    .await
                    .map_err(db)?;
                }
                Ok((StatusCode::ACCEPTED, json!({ "accepted": batch.events.len() })))
            })
        }),
    )
    .await
}

/// `POST /control/v1/instances/{instance_id}/budget-override` (decision 16).
pub(crate) async fn budget_override(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    Path(instance): Path<String>,
    body: Bytes,
) -> Response {
    let request: BudgetOverride = match parse_body(&body) {
        Ok(r) => r,
        Err(problem) => return problem.into_response(),
    };
    if !matches!(
        request.approver_role.as_str(),
        "operator" | "buyer" | "provider_admin"
    ) {
        return Problem::invalid("approver_role is operator, buyer or provider_admin")
            .into_response();
    }
    if request.limit_usd.is_sign_negative() {
        return Problem::invalid("limit_usd cannot be negative").into_response();
    }
    for (name, value, max) in [
        ("hour_bucket", &request.hour_bucket, 64),
        ("approver_subject", &request.approver_subject, 128),
        ("reason", &request.reason, 512),
    ] {
        if let Err(problem) = short(name, value, max) {
            return problem.into_response();
        }
    }
    let hash = request_hash(
        "POST",
        &format!("/control/v1/instances/{instance}/budget-override"),
        &body,
    );
    let caller = c.caller.clone();
    svc.idempotent(
        &c.caller,
        &key,
        &hash,
        Box::new(move |conn| {
            Box::pin(async move {
                let db = |e: sqlx::Error| Service::db(&e);
                match store::owner(conn, &instance).await.map_err(db)? {
                    Some((owner, true)) if owner == caller => {}
                    _ => return Err(no_instance(&instance)),
                }
                let ctx = store::context(conn, &instance)
                    .await
                    .map_err(db)?
                    .ok_or_else(|| no_instance(&instance))?;
                let detail = json!({ "approver_subject": request.approver_subject,
                    "approver_role": request.approver_role, "reason": request.reason });
                sqlx::query(
                    "INSERT INTO p_inference_gateway.budgets (instance_id, hour_bucket, limit_usd, override)
                     VALUES ($1, $2, $3, $4)
                     ON CONFLICT (instance_id, hour_bucket) DO UPDATE SET limit_usd = EXCLUDED.limit_usd,
                         override = EXCLUDED.override, hard_sent_at = NULL, soft_sent_at = NULL",
                )
                .bind(&instance)
                .bind(&request.hour_bucket)
                .bind(request.limit_usd)
                .bind(&detail)
                .execute(&mut *conn)
                .await
                .map_err(db)?;
                audit(
                    conn,
                    "llm.budget.override",
                    format!("{caller}/{instance}"),
                    json!({ "caller": caller, "instance_id": instance, "hour_bucket": request.hour_bucket,
                            "limit_usd": request.limit_usd.to_string(), "override": detail }),
                )
                .await?;
                store::event(
                    conn,
                    &ctx.inst,
                    "budget.override_applied",
                    json!({ "hour_bucket": request.hour_bucket, "limit_usd": request.limit_usd.to_string(),
                            "approver_role": request.approver_role }),
                )
                .await
                .map_err(db)?;
                Ok((
                    StatusCode::OK,
                    serde_json::to_value(&request).map_err(|_| Problem::internal())?,
                ))
            })
        }),
    )
    .await
}

/// `POST /control/v1/instances/{instance_id}/capture`: not built yet (spec 017 decision 24).
pub(crate) async fn capture(Caller(_c): Caller) -> Problem {
    Problem::route_not_implemented(
        "POST /control/v1/instances/{instance_id}/capture",
        "v0 stores no prompt or response body",
    )
}

/// `POST /control/v1/kill` (decision 23).
#[allow(
    clippy::too_many_lines,
    reason = "validation, then one kill switch's rows, audit and event"
)]
pub(crate) async fn kill(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    body: Bytes,
) -> Response {
    let request: KillRequest = match parse_body(&body) {
        Ok(r) => r,
        Err(problem) => return problem.into_response(),
    };
    match request.scope.as_str() {
        "global" => {
            return Problem::forbidden("the global kill switch is Ever One staff's")
                .into_response();
        }
        "instance" | "group" | "client" | "tenant" | "label" | "model_provider" => {}
        _ => {
            return Problem::invalid(
                "scope is instance, group, client, tenant, label or model_provider",
            )
            .into_response();
        }
    }
    for (name, value, max) in [
        ("id", &request.id, 320),
        ("reason", &request.reason, 512),
        ("issued_by", &request.issued_by, 128),
    ] {
        if let Err(problem) = short(name, value, max) {
            return problem.into_response();
        }
    }
    if request.scope == "label" && request.id.split_once('=').is_none_or(|(k, _)| k.is_empty()) {
        return Problem::invalid("a label kill's id is key=value").into_response();
    }
    if request.scope != "model_provider" && request.tenant_id.is_none() {
        return Problem::invalid("tenant_id is required for every scope but model_provider")
            .into_response();
    }
    let hash = request_hash("POST", "/control/v1/kill", &body);
    let caller = c.caller.clone();
    svc.idempotent(
        &c.caller,
        &key,
        &hash,
        Box::new(move |conn| {
            Box::pin(async move {
                let db = |e: sqlx::Error| Service::db(&e);
                let tenant = request.tenant_id.clone().unwrap_or_default();
                if request.scope != "model_provider" && !tenant_exists(conn, &caller, &tenant).await? {
                    return Err(no_tenant(&tenant));
                }
                if request.scope == "instance" {
                    let ok = sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS (SELECT 1 FROM p_inference_gateway.instances
                          WHERE instance_id = $1 AND caller = $2 AND tenant_id = $3)",
                    )
                    .bind(&request.id)
                    .bind(&caller)
                    .bind(&tenant)
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(db)?;
                    if !ok {
                        return Err(no_instance(&request.id));
                    }
                }
                let kill_id = mint("kill");
                sqlx::query(
                    "INSERT INTO p_inference_gateway.kills (kill_id, caller, scope, scope_id, tenant_id, reason, issued_by)
                     VALUES ($1, $2, $3, $4, $5, $6, $7)",
                )
                .bind(&kill_id)
                .bind(&caller)
                .bind(&request.scope)
                .bind(&request.id)
                .bind(&request.tenant_id)
                .bind(&request.reason)
                .bind(&request.issued_by)
                .execute(&mut *conn)
                .await
                .map_err(db)?;
                audit(
                    conn,
                    "llm.kill.applied",
                    format!("{caller}/{kill_id}"),
                    json!({ "caller": caller, "kill_id": kill_id, "scope": request.scope, "id": request.id,
                            "tenant_id": request.tenant_id, "reason": request.reason, "issued_by": request.issued_by }),
                )
                .await?;
                store::raw_event(
                    conn,
                    &caller,
                    "kill.applied",
                    (request.scope == "instance").then_some(request.id.as_str()),
                    &tenant,
                    None,
                    &BTreeMap::new(),
                    json!({ "kill_id": kill_id, "scope": request.scope, "id": request.id, "reason": request.reason }),
                )
                .await
                .map_err(db)?;
                Ok((
                    StatusCode::OK,
                    serde_json::to_value(KillCreated { kill_id }).map_err(|_| Problem::internal())?,
                ))
            })
        }),
    )
    .await
}

/// `DELETE /control/v1/kill/{kill_id}`.
pub(crate) async fn lift(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    Subject(subject): Subject,
    Path(kill_id): Path<String>,
) -> Response {
    let hash = request_hash("DELETE", &format!("/control/v1/kill/{kill_id}"), b"");
    let caller = c.caller.clone();
    svc.idempotent(
        &c.caller,
        &key,
        &hash,
        Box::new(move |conn| {
            Box::pin(async move {
                let db = |e: sqlx::Error| Service::db(&e);
                let active: bool = sqlx::query_scalar(
                    "SELECT lifted_at IS NULL FROM p_inference_gateway.kills
                      WHERE kill_id = $1 AND caller = $2 FOR UPDATE",
                )
                .bind(&kill_id)
                .bind(&caller)
                .fetch_optional(&mut *conn)
                .await
                .map_err(db)?
                .ok_or_else(|| Problem::not_found(format!("no kill switch `{kill_id}` for this caller")))?;
                if !active {
                    return Ok((StatusCode::NO_CONTENT, Value::Null));
                }
                let row = sqlx::query(
                    "UPDATE p_inference_gateway.kills SET lifted_at = now()
                      WHERE kill_id = $1 AND caller = $2
                      RETURNING scope, scope_id, coalesce(tenant_id, '') AS tenant_id",
                )
                .bind(&kill_id)
                .bind(&caller)
                .fetch_one(&mut *conn)
                .await
                .map_err(db)?;
                let scope: String = row.try_get("scope").map_err(db)?;
                let tenant: String = row.try_get("tenant_id").map_err(db)?;
                audit(
                    conn,
                    "llm.kill.lifted",
                    format!("{caller}/{kill_id}"),
                    json!({ "caller": caller, "kill_id": kill_id, "scope": scope, "subject": subject }),
                )
                .await?;
                store::raw_event(
                    conn,
                    &caller,
                    "kill.lifted",
                    None,
                    &tenant,
                    None,
                    &BTreeMap::new(),
                    json!({ "kill_id": kill_id, "scope": scope }),
                )
                .await
                .map_err(db)?;
                Ok((StatusCode::NO_CONTENT, Value::Null))
            })
        }),
    )
    .await
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct UsageQuery {
    tenant_id: Option<String>,
    client_id: Option<String>,
    group_id: Option<String>,
    instance_id: Option<String>,
    label: Option<String>,
    runtime: Option<String>,
    from: Option<String>,
    to: Option<String>,
    group_by: Option<String>,
    after: Option<String>,
    period: Option<String>,
    wait: Option<u32>,
}

fn instant(name: &str, value: Option<&String>) -> Result<Option<OffsetDateTime>, Problem> {
    value
        .map(|v| {
            OffsetDateTime::parse(v, &time::format_description::well_known::Rfc3339)
                .map_err(|_| Problem::invalid(format!("{name} is an RFC 3339 instant")))
        })
        .transpose()
}

/// `GET /control/v1/usage` (IG §3.2): `tenant_id` is mandatory unless the query is keyed by an
/// instance of this caller.
#[allow(
    clippy::too_many_lines,
    reason = "the query's validation, its scope check and the one statement"
)]
pub(crate) async fn usage(
    State(svc): State<Svc>,
    Caller(c): Caller,
    query: Result<Query<UsageQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, Problem> {
    let Query(q) = query.map_err(|e| Problem::invalid(e.body_text()))?;
    let group_by = q.group_by.clone().unwrap_or_else(|| "instance".to_owned());
    let (expr, label_key) = match group_by.as_str() {
        "instance" => ("instance_id", String::new()),
        "model" => ("model", String::new()),
        "model_provider" => ("model_provider", String::new()),
        "class" => ("task_class", String::new()),
        "runtime" => ("runtime", String::new()),
        "client" => ("client_id", String::new()),
        "group" => ("coalesce(group_id, '')", String::new()),
        "hour" => (
            "to_char(hour_utc AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:00:00\"Z\"')",
            String::new(),
        ),
        other => match other.strip_prefix("label:") {
            Some(k) if !k.is_empty() && k.len() <= 64 => {
                ("coalesce(labels ->> $10, '')", k.to_owned())
            }
            _ => {
                return Err(Problem::invalid(
                    "group_by is instance, model, model_provider, class, runtime, hour, group, client or label:<key>",
                ));
            }
        },
    };
    let label_filter = q
        .label
        .as_ref()
        .map(|l| {
            l.split_once(':')
                .filter(|(k, _)| !k.is_empty())
                .map(|(k, v)| json!({ k: v }))
                .ok_or_else(|| Problem::invalid("label is key:value"))
        })
        .transpose()?;
    let from = instant("from", q.from.as_ref())?;
    let to = instant("to", q.to.as_ref())?;
    let mut conn = svc.pool.acquire().await.map_err(|e| Service::db(&e))?;
    match (&q.tenant_id, &q.instance_id) {
        (Some(tenant), _) => {
            if !tenant_exists(&mut conn, &c.caller, tenant).await? {
                return Err(no_tenant(tenant));
            }
        }
        (None, Some(instance)) => match store::owner(&mut conn, instance)
            .await
            .map_err(|e| Service::db(&e))?
        {
            Some((owner, _)) if owner == c.caller => {}
            _ => return Err(no_instance(instance)),
        },
        (None, None) => {
            return Err(Problem::invalid(
                "tenant_id is mandatory unless instance_id is given",
            ));
        }
    }
    let sql = format!(
        "SELECT {expr} AS k, sum(requests)::bigint AS requests, sum(fallbacks)::bigint AS fallbacks,
                sum(input_tokens)::bigint AS input_tokens, sum(output_tokens)::bigint AS output_tokens,
                sum(cache_read_tokens)::bigint AS cache_read_tokens,
                sum(cache_write_tokens)::bigint AS cache_write_tokens, sum(cost_usd) AS cost_usd
           FROM p_inference_gateway.usage_hourly
          WHERE caller = $1
            AND ($2::text IS NULL OR tenant_id = $2)
            AND ($3::text IS NULL OR client_id = $3)
            AND ($4::text IS NULL OR group_id = $4)
            AND ($5::text IS NULL OR instance_id = $5)
            AND ($6::text IS NULL OR runtime = $6)
            AND ($7::jsonb IS NULL OR labels @> $7)
            AND ($8::timestamptz IS NULL OR hour_utc >= $8)
            AND ($9::timestamptz IS NULL OR hour_utc < $9)
            AND ($10::text IS NOT NULL)
          GROUP BY 1 ORDER BY 1"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&c.caller)
        .bind(&q.tenant_id)
        .bind(&q.client_id)
        .bind(&q.group_id)
        .bind(&q.instance_id)
        .bind(&q.runtime)
        .bind(&label_filter)
        .bind(from)
        .bind(to)
        .bind(&label_key)
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| Service::db(&e))?;
    let n = |r: &sqlx::postgres::PgRow, name: &str| -> u64 {
        r.try_get::<i64, _>(name)
            .ok()
            .and_then(|v| u64::try_from(v).ok())
            .unwrap_or_default()
    };
    let out: Vec<UsageRow> = rows
        .iter()
        .map(|r| UsageRow {
            group: BTreeMap::from([(
                group_by.clone(),
                r.try_get::<String, _>("k").unwrap_or_default(),
            )]),
            input_tokens: n(r, "input_tokens"),
            output_tokens: n(r, "output_tokens"),
            cache_read_tokens: n(r, "cache_read_tokens"),
            cache_write_tokens: n(r, "cache_write_tokens"),
            cost_usd: r
                .try_get::<Decimal, _>("cost_usd")
                .unwrap_or_default()
                .round_dp(6),
            requests: n(r, "requests"),
            fallbacks: n(r, "fallbacks"),
        })
        .collect();
    Ok(json(StatusCode::OK, &out))
}

/// `GET /control/v1/usage/hourly` (decision 20).
pub(crate) async fn usage_hourly(
    State(svc): State<Svc>,
    Caller(c): Caller,
    query: Result<Query<UsageQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, Problem> {
    let Query(q) = query.map_err(|e| Problem::invalid(e.body_text()))?;
    let tenant = q
        .tenant_id
        .ok_or_else(|| Problem::invalid("tenant_id is required"))?;
    let after = Cursor::parse(q.after.as_deref().unwrap_or("0"))
        .ok_or_else(|| Problem::invalid("after is a cursor"))?;
    let mut conn = svc.pool.acquire().await.map_err(|e| Service::db(&e))?;
    if !tenant_exists(&mut conn, &c.caller, &tenant).await? {
        return Err(no_tenant(&tenant));
    }
    let (rows, cursor) = store::hourly(&mut conn, &c.caller, &tenant, &after)
        .await
        .map_err(|e| Service::db(&e))?;
    Ok(json(
        StatusCode::OK,
        &UsageHourlyPage {
            rows,
            cursor: cursor.to_string(),
        },
    ))
}

/// `GET /control/v1/tenants/{tenant_id}/statements?period=YYYY-MM` (decision 21).
pub(crate) async fn statements(
    State(svc): State<Svc>,
    Caller(c): Caller,
    Path(tenant): Path<String>,
    query: Result<Query<UsageQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, Problem> {
    let Query(q) = query.map_err(|e| Problem::invalid(e.body_text()))?;
    let period = q
        .period
        .ok_or_else(|| Problem::invalid("period (YYYY-MM) is required"))?;
    let mut conn = svc.pool.acquire().await.map_err(|e| Service::db(&e))?;
    if !tenant_exists(&mut conn, &c.caller, &tenant).await? {
        return Err(no_tenant(&tenant));
    }
    let mut statement = crate::statement::build(
        &mut conn,
        &c.caller,
        &tenant,
        &period,
        OffsetDateTime::now_utc(),
    )
    .await
    .map_err(|e| Service::db(&e))?
    .ok_or_else(|| Problem::invalid("period is YYYY-MM"))?;
    svc.key.sign(&mut statement);
    Ok(json(StatusCode::OK, &statement))
}

/// `GET /control/v1/health`: the configured providers (decision 24).
pub(crate) async fn health(State(svc): State<Svc>, Caller(_c): Caller) -> Response {
    let model_providers = svc
        .settings
        .model_providers
        .keys()
        .map(|name| ModelProviderHealth {
            name: name.clone(),
            ok: svc.provider_key(name).is_some(),
        })
        .collect();
    json(
        StatusCode::OK,
        &InferenceHealth {
            status: "ok".to_owned(),
            model_providers,
        },
    )
}

/// `GET /control/v1/events?after=&wait=` (≤ 30 s long poll).
pub(crate) async fn events(
    State(svc): State<Svc>,
    Caller(c): Caller,
    query: Result<Query<UsageQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, Problem> {
    let Query(q) = query.map_err(|e| Problem::invalid(e.body_text()))?;
    let after = Cursor::parse(q.after.as_deref().unwrap_or("0"))
        .ok_or_else(|| Problem::invalid("after is a cursor"))?;
    let deadline =
        tokio::time::Instant::now() + Duration::from_secs(u64::from(q.wait.unwrap_or(0).min(30)));
    loop {
        let (events, cursor) = {
            let mut conn = svc.pool.acquire().await.map_err(|e| Service::db(&e))?;
            store::events(&mut conn, &c.caller, &after)
                .await
                .map_err(|e| Service::db(&e))?
        };
        if !events.is_empty() || tokio::time::Instant::now() >= deadline {
            return Ok(json(
                StatusCode::OK,
                &EventPage {
                    events,
                    cursor: cursor.to_string(),
                },
            ));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}
