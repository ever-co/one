//! The Provisioner API v1 routes (PS §2A.3) on the platform listener.

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use ever_one_audit::Entry;
use ever_one_core::Principal;
use ever_one_platform_api::CallerIdentity;
use ever_one_platform_api::ids::{request_hash, valid_id};
use ever_one_platform_api::policy::{
    Effective, Placement, PlacementRequest, TargetSnapshot, check_tenant_quota_total, effective,
    place, place_batch, validate_policy,
};
use ever_one_platform_api::provisioner::{
    CapacityResponse, Headroom, Isolation, MachineSpec, Mode, SizeClass, TargetPolicy,
    TargetPolicyView, TenantQuota,
};
use ever_one_platform_api::server::{Caller, IdempotencyKey, Subject, json, parse_body};
use ever_one_platform_api::{Code, Problem};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::machines_api as m;
use crate::mstore;
use crate::store::{self, QuotaRow};
use crate::{Outcome, Service};

type Svc = Arc<Service>;

/// Every route of the Provisioner API v1. Unknown paths fall through to the listener's `404`.
pub(crate) fn router(svc: Svc) -> Router {
    Router::new()
        .route("/v1/openapi.json", get(openapi))
        .route(
            "/v1/tenants/{tenant_id}/quota",
            get(get_quota).put(put_quota),
        )
        .route(
            "/v1/tenants/{tenant_id}/target-policy",
            get(get_tenant_policy).put(put_tenant_policy),
        )
        .route(
            "/v1/tenants/{tenant_id}/clients/{client_id}/target-policy",
            get(get_client_policy).put(put_client_policy),
        )
        .route("/v1/tenants/{tenant_id}/targets", get(list_targets))
        .route(
            "/v1/tenants/{tenant_id}/targets/{target}",
            put(tenant_target_write).post(tenant_target_write),
        )
        .route(
            "/v1/tenants/{tenant_id}/cost-statements",
            get(cost_statements),
        )
        .route("/v1/capacity", get(capacity))
        .route(
            "/v1/machines",
            get(m::list_machines).post(m::create_machine),
        )
        .route(
            "/v1/machines/{machine}",
            get(m::get_machine).post(m::machine_verb),
        )
        .route("/v1/machines/{machine}/egress", put(m::machine_egress))
        .route("/v1/machines/{machine}/exports", post(crate::exports::open))
        .route(
            "/v1/exports/{export}",
            get(crate::exports::get).post(crate::exports::verb),
        )
        .route(
            "/v1/instances/{instance}/exports",
            get(crate::exports::list),
        )
        .route(
            "/v1/instances/{instance}/legal-hold",
            put(crate::wipe::legal_hold),
        )
        .route("/v1/instances/{instance}", post(crate::wipe::instance_verb))
        .route("/v1/batches", post(m::create_batch))
        .route("/v1/batches/{batch}", get(m::get_batch))
        .route("/v1/events", get(m::events))
        .route("/v1/jobs/{job}", get(m::get_job))
        .route("/v1/images", get(empty_list))
        .route("/v1/cost-report", get(cost_report))
        .layer(middleware::from_fn_with_state(svc.clone(), registered))
        .with_state(svc)
}

/// `401` without a caller, `403` for a caller the provisioner does not know (PS §3.4).
async fn registered(State(svc): State<Svc>, request: Request, next: Next) -> Response {
    let Some(identity) = request.extensions().get::<CallerIdentity>() else {
        return Problem::unauthorized("a client certificate from Ever One's caller CA is required")
            .into_response();
    };
    if svc.caller(&identity.caller).is_none() {
        return Problem::forbidden(format!(
            "caller `{}` is not registered with the provisioner (spec 014 decision 7)",
            identity.caller
        ))
        .into_response();
    }
    next.run(request).await
}

async fn openapi() -> Response {
    json(
        StatusCode::OK,
        &ever_one_platform_api::openapi::provisioner_v1(),
    )
}

fn no_tenant(tenant: &str) -> Problem {
    Problem::not_found(format!("no tenant `{tenant}` for this caller"))
}

async fn conn(svc: &Service) -> Result<sqlx::pool::PoolConnection<sqlx::Postgres>, Problem> {
    svc.pool.acquire().await.map_err(|e| Service::db(&e))
}

async fn audit(
    conn: &mut PgConnection,
    action: &str,
    caller: &str,
    tenant: &str,
    subject: Option<&str>,
    data: Value,
) -> Result<(), Problem> {
    let entry = Entry::new(&Principal::System, action)
        .target(format!("{caller}/{tenant}"))
        .data(json!({ "caller": caller, "tenant_id": tenant, "subject": subject, "change": data }));
    ever_one_audit::record(conn, &entry)
        .await
        .map(|_| ())
        .map_err(|error| {
            tracing::error!(%error, "provisioner: audit");
            Problem::internal()
        })
}

// ── tenants and quotas ─────────────────────────────────────────────────────────────────────

async fn get_quota(
    State(svc): State<Svc>,
    Caller(c): Caller,
    Path(tenant): Path<String>,
) -> Result<Response, Problem> {
    let mut conn = conn(&svc).await?;
    let row = store::quota(&mut conn, &c.caller, &tenant)
        .await
        .map_err(|e| Service::db(&e))?
        .ok_or_else(|| no_tenant(&tenant))?;
    let used = mstore::usage(&mut conn, &c.caller, &tenant)
        .await
        .map_err(|e| Service::db(&e))?;
    Ok(json(StatusCode::OK, &row.view(&tenant, used)))
}

async fn put_quota(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    Subject(subject): Subject,
    Path(tenant): Path<String>,
    body: Bytes,
) -> Response {
    let wanted = match quota_body(&tenant, &body) {
        Ok(wanted) => wanted,
        Err(problem) => return problem.into_response(),
    };
    let hash = request_hash("PUT", &format!("/v1/tenants/{tenant}/quota"), &body);
    let op_svc = svc.clone();
    let caller = c.caller.clone();
    svc.idempotent(
        &c.caller,
        &key,
        &hash,
        Box::new(move |conn| Box::pin(op_put_quota(conn, op_svc, caller, tenant, subject, wanted))),
    )
    .await
}

/// The request rules of a quota write, checked before the idempotency key (spec 014 decision 9).
fn quota_body(tenant: &str, body: &Bytes) -> Result<TenantQuota, Problem> {
    if !valid_id(tenant) {
        return Err(Problem::invalid(
            "tenant_id must match [A-Za-z0-9._-]{1,64}",
        ));
    }
    let wanted: TenantQuota = parse_body(body)?;
    wanted.validate().map_err(Problem::invalid)?;
    Ok(wanted)
}

async fn op_put_quota(
    conn: &mut PgConnection,
    svc: Svc,
    caller: String,
    tenant: String,
    subject: Option<String>,
    wanted: TenantQuota,
) -> Outcome {
    let defaults = &svc.settings.default_quota;
    store::ensure_tenant(conn, &caller, &tenant, defaults)
        .await
        .map_err(|e| Service::db(&e))?;
    if !store::lock_tenant(conn, &caller, &tenant)
        .await
        .map_err(|e| Service::db(&e))?
    {
        return Err(no_tenant(&tenant));
    }
    config_managed(conn, &caller, &tenant, "quota").await?;
    let current = store::quota(conn, &caller, &tenant)
        .await
        .map_err(|e| Service::db(&e))?
        .ok_or_else(|| no_tenant(&tenant))?;
    if let Some(version) = wanted.version
        && version != current.version
    {
        return Err(Problem::new(
            Code::Conflict,
            format!("the quota is at version {}, not {version}", current.version),
        )
        .reason("version_mismatch"));
    }
    let row = QuotaRow {
        max_machines: wanted.max_machines.unwrap_or(defaults.max_machines),
        max_running: wanted.max_running.unwrap_or(defaults.max_running),
        max_vcpu: wanted.max_vcpu.unwrap_or(defaults.max_vcpu),
        max_concurrent_provisioning: wanted
            .max_concurrent_provisioning
            .unwrap_or(defaults.max_concurrent_provisioning),
        max_machine_eur_month: wanted.max_machine_eur_month,
        direct_ssh: wanted.direct_ssh.unwrap_or(false),
        version: current.version,
        updated_at: current.updated_at,
    };
    store::put_quota(conn, &caller, &tenant, &row)
        .await
        .map_err(|e| Service::db(&e))?;
    let stored = store::quota(conn, &caller, &tenant)
        .await
        .map_err(|e| Service::db(&e))?
        .ok_or_else(Problem::internal)?;
    audit(
        conn,
        "provisioner.quota_set",
        &caller,
        &tenant,
        subject.as_deref(),
        json!({ "version": stored.version }),
    )
    .await?;
    let used = mstore::usage(conn, &caller, &tenant)
        .await
        .map_err(|e| Service::db(&e))?;
    let view = serde_json::to_value(stored.view(&tenant, used)).map_err(|_| Problem::internal())?;
    Ok((StatusCode::OK, view))
}

/// `409 conflict {reason: config_managed}` for a layer the static policy file owns (spec 015
/// decision 23).
async fn config_managed(
    conn: &mut PgConnection,
    caller: &str,
    tenant: &str,
    scope: &str,
) -> Result<(), Problem> {
    if mstore::config_managed(conn, caller, tenant, scope)
        .await
        .map_err(|e| Service::db(&e))?
    {
        return Err(Problem::new(
            Code::Conflict,
            format!(
                "this {scope} layer is managed by the installation's static policy file (spec 015 decision 23); change the file (this build has no admin API for it)"
            ),
        )
        .reason("config_managed"));
    }
    Ok(())
}

// ── target policy ──────────────────────────────────────────────────────────────────────────

async fn get_tenant_policy(
    State(svc): State<Svc>,
    Caller(c): Caller,
    Path(tenant): Path<String>,
) -> Result<Response, Problem> {
    read_policy(&svc, &c.caller, &tenant, None).await
}

async fn get_client_policy(
    State(svc): State<Svc>,
    Caller(c): Caller,
    Path((tenant, client)): Path<(String, String)>,
) -> Result<Response, Problem> {
    read_policy(&svc, &c.caller, &tenant, Some(client)).await
}

async fn read_policy(
    svc: &Service,
    caller: &str,
    tenant: &str,
    client: Option<String>,
) -> Result<Response, Problem> {
    let mut conn = conn(svc).await?;
    if !store::tenant_exists(&mut conn, caller, tenant)
        .await
        .map_err(|e| Service::db(&e))?
    {
        return Err(no_tenant(tenant));
    }
    let (policy, version, updated_at) =
        store::policy(&mut conn, caller, tenant, client.as_deref().unwrap_or(""))
            .await
            .map_err(|e| Service::db(&e))?
            .ok_or_else(|| match &client {
                Some(client) => Problem::not_found(format!(
                    "no target policy for client `{client}`; the tenant's applies"
                )),
                None => Problem::not_found(
                    "no target policy for this tenant; the platform default applies",
                ),
            })?;
    Ok(json(
        StatusCode::OK,
        &policy_view(tenant, client, policy, version, updated_at),
    ))
}

fn policy_view(
    tenant: &str,
    client: Option<String>,
    mut policy: TargetPolicy,
    version: u64,
    updated_at: time::OffsetDateTime,
) -> TargetPolicyView {
    policy.version = Some(version);
    TargetPolicyView {
        tenant_id: tenant.to_owned(),
        client_id: client,
        policy,
        version,
        updated_at,
    }
}

async fn put_tenant_policy(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    Subject(subject): Subject,
    Path(tenant): Path<String>,
    body: Bytes,
) -> Response {
    let policy = match policy_body(&svc, &tenant, None, &body) {
        Ok(policy) => policy,
        Err(problem) => return problem.into_response(),
    };
    let hash = request_hash("PUT", &format!("/v1/tenants/{tenant}/target-policy"), &body);
    let op_svc = svc.clone();
    let caller = c.caller.clone();
    svc.idempotent(
        &c.caller,
        &key,
        &hash,
        Box::new(move |conn| {
            Box::pin(op_put_policy(
                conn, op_svc, caller, tenant, None, subject, policy,
            ))
        }),
    )
    .await
}

async fn put_client_policy(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    Subject(subject): Subject,
    Path((tenant, client)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let policy = match policy_body(&svc, &tenant, Some(&client), &body) {
        Ok(policy) => policy,
        Err(problem) => return problem.into_response(),
    };
    let hash = request_hash(
        "PUT",
        &format!("/v1/tenants/{tenant}/clients/{client}/target-policy"),
        &body,
    );
    let op_svc = svc.clone();
    let caller = c.caller.clone();
    svc.idempotent(
        &c.caller,
        &key,
        &hash,
        Box::new(move |conn| {
            Box::pin(op_put_policy(
                conn,
                op_svc,
                caller,
                tenant,
                Some(client),
                subject,
                policy,
            ))
        }),
    )
    .await
}

/// The request rules of a policy write, checked before the idempotency key (spec 014 decision 9).
fn policy_body(
    svc: &Service,
    tenant: &str,
    client: Option<&str>,
    body: &Bytes,
) -> Result<TargetPolicy, Problem> {
    if !valid_id(tenant) || client.is_some_and(|c| !valid_id(c)) {
        return Err(Problem::invalid(
            "tenant_id and client_id must match [A-Za-z0-9._-]{1,64}",
        ));
    }
    let policy: TargetPolicy = parse_body(body)?;
    validate_policy(&policy, &svc.residencies).map_err(Problem::invalid)?;
    Ok(policy)
}

async fn op_put_policy(
    conn: &mut PgConnection,
    svc: Svc,
    caller: String,
    tenant: String,
    client: Option<String>,
    subject: Option<String>,
    policy: TargetPolicy,
) -> Outcome {
    // The first tenant-layer PUT creates the tenant (PS §2B rule 4); a client layer needs it.
    if client.is_none() {
        store::ensure_tenant(conn, &caller, &tenant, &svc.settings.default_quota)
            .await
            .map_err(|e| Service::db(&e))?;
    }
    // Serialises writes to this tenant, so the version check below sees the committed layer.
    if !store::lock_tenant(conn, &caller, &tenant)
        .await
        .map_err(|e| Service::db(&e))?
    {
        return Err(no_tenant(&tenant));
    }
    let scope = client.as_deref().unwrap_or("");
    let managed_scope = client
        .as_deref()
        .map_or_else(|| "tenant".to_owned(), |c| format!("client:{c}"));
    config_managed(conn, &caller, &tenant, &managed_scope).await?;
    let current = store::policy(conn, &caller, &tenant, scope)
        .await
        .map_err(|e| Service::db(&e))?;
    if let Some(wanted) = policy.version {
        let have = current.as_ref().map_or(0, |(_, v, _)| *v);
        if wanted != have {
            return Err(Problem::new(
                Code::Conflict,
                format!("the policy is at version {have}, not {wanted}"),
            )
            .reason("version_mismatch"));
        }
    }
    let version = store::put_policy(conn, &caller, &tenant, scope, &policy)
        .await
        .map_err(|e| Service::db(&e))?;
    audit(
        conn,
        "provisioner.policy_set",
        &caller,
        &tenant,
        subject.as_deref(),
        json!({ "client_id": client, "version": version }),
    )
    .await?;
    let (stored, version, updated_at) = store::policy(conn, &caller, &tenant, scope)
        .await
        .map_err(|e| Service::db(&e))?
        .ok_or_else(Problem::internal)?;
    let view = serde_json::to_value(policy_view(&tenant, client, stored, version, updated_at))
        .map_err(|_| Problem::internal())?;
    Ok((StatusCode::OK, view))
}

// ── targets and placement ──────────────────────────────────────────────────────────────────

async fn list_targets(
    State(svc): State<Svc>,
    Caller(c): Caller,
    Path(tenant): Path<String>,
) -> Result<Response, Problem> {
    let mut conn = conn(&svc).await?;
    if !store::tenant_exists(&mut conn, &c.caller, &tenant)
        .await
        .map_err(|e| Service::db(&e))?
    {
        return Err(no_tenant(&tenant));
    }
    let views: Vec<_> = svc
        .settings
        .platform_targets
        .iter()
        .filter(|t| t.admits(&c.caller, &tenant))
        .map(|t| t.view(svc.backends.get(&t.backend).is_some()))
        .collect();
    Ok(json(StatusCode::OK, &views))
}

async fn tenant_target_write(
    State(svc): State<Svc>,
    Caller(c): Caller,
    Path((tenant, _target)): Path<(String, String)>,
) -> Result<Response, Problem> {
    let mut conn = conn(&svc).await?;
    if !store::tenant_exists(&mut conn, &c.caller, &tenant)
        .await
        .map_err(|e| Service::db(&e))?
    {
        return Err(no_tenant(&tenant));
    }
    Err(Problem::route_not_implemented(
        "tenant-owned targets (register, :verify, :drain, :disable)",
        "they need credential custody",
    ))
}

/// The tenant's and client's stored layers and the effective policy for a mode.
async fn effective_for(
    conn: &mut PgConnection,
    svc: &Service,
    caller: &str,
    tenant: &str,
    client: Option<&str>,
    mode: Mode,
) -> Result<Effective, Problem> {
    let tenant_layer = store::policy(conn, caller, tenant, "")
        .await
        .map_err(|e| Service::db(&e))?
        .map(|(p, _, _)| p);
    let client_layer = match client {
        Some(client) => store::policy(conn, caller, tenant, client)
            .await
            .map_err(|e| Service::db(&e))?
            .map(|(p, _, _)| p),
        None => None,
    };
    Ok(effective(
        &svc.settings.default_policy,
        tenant_layer.as_ref(),
        client_layer.as_ref(),
        mode,
    ))
}

pub(crate) fn snapshots<'a>(
    svc: &'a Service,
    counts: &std::collections::BTreeMap<String, (u32, u32, u32)>,
) -> Vec<TargetSnapshot<'a>> {
    svc.settings
        .platform_targets
        .iter()
        .map(|t| {
            let (machines, running, vcpu) = counts.get(&t.target_id).copied().unwrap_or_default();
            TargetSnapshot {
                target: t,
                backend_available: svc.backends.get(&t.backend).is_some(),
                machines,
                running,
                vcpu,
                capacity: None,
            }
        })
        .collect()
}

/// `GET /v1/capacity` query.
#[derive(Debug, Deserialize)]
struct CapacityQuery {
    tenant_id: String,
    client_id: Option<String>,
    mode: Option<Mode>,
    residency: String,
    size_class: Option<SizeClass>,
    backend: Option<String>,
    target_id: Option<String>,
    isolation: Option<Isolation>,
}

async fn capacity(
    State(svc): State<Svc>,
    Caller(c): Caller,
    query: Result<Query<CapacityQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, Problem> {
    let Query(q) = query.map_err(|e| Problem::invalid(e.body_text()))?;
    let mut conn = conn(&svc).await?;
    let quota = store::quota(&mut conn, &c.caller, &q.tenant_id)
        .await
        .map_err(|e| Service::db(&e))?
        .ok_or_else(|| no_tenant(&q.tenant_id))?;
    let mode = q.mode.unwrap_or(Mode::Production);
    let eff = effective_for(
        &mut conn,
        &svc,
        &c.caller,
        &q.tenant_id,
        q.client_id.as_deref(),
        mode,
    )
    .await?;
    let counts = mstore::per_target(&mut conn)
        .await
        .map_err(|e| Service::db(&e))?;
    let targets = snapshots(&svc, &counts);
    let size = q.size_class.unwrap_or(SizeClass::Standard);
    let request = PlacementRequest {
        caller: &c.caller,
        tenant_id: &q.tenant_id,
        residency: &q.residency,
        backend: q.backend.as_deref().filter(|b| *b != "auto"),
        target_id: q.target_id.as_deref(),
        isolation: q.isolation.unwrap_or_default(),
        size,
        disk_gb: 80,
    };
    let placement = place(&eff, &request, &targets)?;
    let used = mstore::usage(&mut conn, &c.caller, &q.tenant_id)
        .await
        .map_err(|e| Service::db(&e))?;
    let view = quota.view(&q.tenant_id, used);
    Ok(json(
        StatusCode::OK,
        &CapacityResponse {
            candidates: placement.candidates,
            chosen_target_id: placement.chosen,
            tenant_quota: Headroom {
                limit: view.max_machines,
                used: view.used.machines,
            },
        },
    ))
}

/// Quota (tenant, then global) for all `members`, then each member's placement under its own
/// policy (PS §2C, §7.10, §9.2), before any backend call. The members share one tenant. The tenant
/// row is locked first, so two requests cannot both pass the same headroom.
pub(crate) async fn admit(
    conn: &mut PgConnection,
    svc: &Service,
    caller: &str,
    members: &[MachineSpec],
    same_target: bool,
) -> Result<Vec<Placement>, Problem> {
    let Some(first) = members.first() else {
        return Err(Problem::invalid("nothing to place"));
    };
    if !store::lock_tenant(conn, caller, &first.tenant_id)
        .await
        .map_err(|e| Service::db(&e))?
    {
        return Err(no_tenant(&first.tenant_id));
    }
    let quota = store::quota(conn, caller, &first.tenant_id)
        .await
        .map_err(|e| Service::db(&e))?
        .ok_or_else(|| no_tenant(&first.tenant_id))?;
    let used = mstore::usage(conn, caller, &first.tenant_id)
        .await
        .map_err(|e| Service::db(&e))?;
    let count = u32::try_from(members.len()).unwrap_or(u32::MAX);
    let vcpu = members
        .iter()
        .fold(0_u32, |sum, m| sum.saturating_add(m.size_class().shape().0));
    check_tenant_quota_total(&quota.view(&first.tenant_id, used), count, vcpu)?;
    // The installation cap and the target limits count every caller's machines: creates take one
    // lock after their tenant's (the only order any path takes them in), so two tenants cannot
    // both pass the last free place.
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('p_provisioner.machines.admission', 15))",
    )
    .execute(&mut *conn)
    .await
    .map_err(|e| Service::db(&e))?;
    let total = mstore::total_machines(conn)
        .await
        .map_err(|e| Service::db(&e))?;
    if total.saturating_add(count) > svc.settings.global_max_machines {
        return Err(Problem::quota(
            "global",
            "the installation's machine cap is reached",
        ));
    }
    let mut placed = Vec::with_capacity(members.len());
    for member in members {
        let eff = effective_for(
            conn,
            svc,
            caller,
            &member.tenant_id,
            member.client_id.as_deref(),
            member.mode,
        )
        .await?;
        let request = PlacementRequest {
            caller,
            tenant_id: &member.tenant_id,
            residency: &member.residency,
            backend: Some(member.backend.as_str()).filter(|b| *b != "auto"),
            target_id: member.target_id.as_deref(),
            isolation: member.machine.isolation,
            size: member.size_class(),
            disk_gb: member.machine.disk_gb.unwrap_or(80),
        };
        placed.push((eff, request));
    }
    let counts = mstore::per_target(conn)
        .await
        .map_err(|e| Service::db(&e))?;
    let placements = place_batch(&placed, &snapshots(svc, &counts), same_target)?;
    // PS §9.2 `max_machine_eur_month`, where the target's cost model prices the machine (a rate
    // card); a provider-priced target is not checked (its backend is not asked for a price).
    if let Some(cap) = quota.max_machine_eur_month {
        for placement in &placements {
            let price = placement
                .candidates
                .iter()
                .find(|c| Some(&c.target_id) == placement.chosen.as_ref())
                .and_then(|c| c.est_cost_eur_hour);
            if let Some(hourly) = price
                && hourly * rust_decimal::Decimal::from(730) > cap
            {
                return Err(Problem::quota(
                    "tenant",
                    format!(
                        "the machine's estimated {} EUR a month is over the tenant's max_machine_eur_month {cap}",
                        (hourly * rust_decimal::Decimal::from(730)).round_dp(2)
                    ),
                ));
            }
        }
    }
    Ok(placements)
}

/// The caller's required labels (spec 014 §2.5 item 10).
pub(crate) fn required_labels(svc: &Service, caller: &str) -> Vec<String> {
    svc.caller(caller)
        .map(|s| s.required_labels.clone())
        .unwrap_or_default()
}

async fn empty_list() -> Response {
    json(StatusCode::OK, &Vec::<Value>::new())
}

/// `GET /v1/cost-report` and `GET /v1/tenants/{t}/cost-statements` query (PS §9.3).
#[derive(Debug, Default, Deserialize)]
struct CostQuery {
    tenant_id: Option<String>,
    from: Option<String>,
    to: Option<String>,
    period: Option<String>,
    group_by: Option<String>,
    format: Option<String>,
}

/// EUR → USD for cost, or `501` (spec 018 decision 16: configuration until the ECB import).
fn fx(svc: &Service) -> Result<rust_decimal::Decimal, Problem> {
    svc.settings.fx_eur_usd.ok_or_else(|| {
        Problem::new(
            Code::Unsupported,
            "cost reports need provisioner.fx_eur_usd (spec 018 decision 16; this build does not import the ECB rate)",
        )
    })
}

fn cost_unavailable(error: &str) -> Problem {
    tracing::error!(error, "provisioner: cost report");
    Problem::new(
        Code::ProviderUnavailable,
        "the cost report could not be built; retry",
    )
}

/// `GET /v1/cost-report` (spec 018 decision 16): cost only, at cost, per group and period.
#[allow(
    clippy::too_many_lines,
    reason = "validation, the report and its CSV form"
)]
async fn cost_report(
    State(svc): State<Svc>,
    Caller(c): Caller,
    query: Result<Query<CostQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, Problem> {
    use std::fmt::Write as _;
    let Query(q) = query.map_err(|e| Problem::invalid(e.body_text()))?;
    let fx = fx(&svc)?;
    let from = q
        .from
        .as_deref()
        .and_then(crate::cost::instant)
        .ok_or_else(|| Problem::invalid("from is YYYY-MM-DD or RFC 3339"))?;
    let to =
        q.to.as_deref()
            .and_then(crate::cost::instant)
            .ok_or_else(|| Problem::invalid("to is YYYY-MM-DD or RFC 3339"))?;
    if to <= from || to - from > time::Duration::days(400) {
        return Err(Problem::invalid("from < to, at most 400 days apart"));
    }
    let period = q.period.unwrap_or_else(|| "month".to_owned());
    if !matches!(period.as_str(), "hour" | "day" | "month") {
        return Err(Problem::invalid("period is hour, day or month"));
    }
    let group_by = q.group_by.unwrap_or_else(|| "instance".to_owned());
    let ok_group = matches!(
        group_by.as_str(),
        "instance" | "tenant" | "client" | "group" | "target" | "backend" | "mode"
    ) || group_by
        .strip_prefix("label:")
        .is_some_and(|k| !k.is_empty() && k.len() <= 64);
    if !ok_group {
        return Err(Problem::invalid(
            "group_by is instance, tenant, client, group, target, backend, mode or label:<key>",
        ));
    }
    if let Some(tenant) = &q.tenant_id {
        let mut conn = conn(&svc).await?;
        if !store::tenant_exists(&mut conn, &c.caller, tenant)
            .await
            .map_err(|e| Service::db(&e))?
        {
            return Err(no_tenant(tenant));
        }
    }
    let rows = crate::cost::report(
        &svc,
        &c.caller,
        &crate::cost::Query {
            tenant: q.tenant_id,
            from,
            to,
            period,
            group_by,
        },
        fx,
    )
    .await
    .map_err(|e| cost_unavailable(&e))?;
    if q.format.as_deref() == Some("csv") {
        let mut csv = String::from(
            "period_start,period_end,tenant_id,client_id,group_id,instance_id,target_id,backend,running_hours,stopped_hours,hibernated_hours,machine_eur,fx_eur_usd,machine_usd,inference_usd,total_usd,cost_basis\n",
        );
        for r in &rows {
            let t = |v: time::OffsetDateTime| {
                v.format(&time::format_description::well_known::Rfc3339)
                    .unwrap_or_default()
            };
            let _ = writeln!(
                csv,
                "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                t(r.period_start),
                t(r.period_end),
                r.tenant_id,
                r.client_id.clone().unwrap_or_default(),
                r.group_id.clone().unwrap_or_default(),
                r.instance_id.clone().unwrap_or_default(),
                r.target_id.clone().unwrap_or_default(),
                r.backend.clone().unwrap_or_default(),
                r.running_hours,
                r.stopped_hours,
                r.hibernated_hours,
                r.machine_eur,
                r.fx_eur_usd,
                r.machine_usd,
                r.inference_usd,
                r.total_usd,
                r.cost_basis
            );
        }
        return Ok(([(axum::http::header::CONTENT_TYPE, "text/csv")], csv).into_response());
    }
    Ok(json(StatusCode::OK, &rows))
}

/// `GET /v1/tenants/{tenant_id}/cost-statements?period=YYYY-MM` (spec 018 decision 16).
async fn cost_statements(
    State(svc): State<Svc>,
    Caller(c): Caller,
    Path(tenant): Path<String>,
    query: Result<Query<CostQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, Problem> {
    let Query(q) = query.map_err(|e| Problem::invalid(e.body_text()))?;
    {
        let mut conn = conn(&svc).await?;
        if !store::tenant_exists(&mut conn, &c.caller, &tenant)
            .await
            .map_err(|e| Service::db(&e))?
        {
            return Err(no_tenant(&tenant));
        }
    }
    let period = q
        .period
        .filter(|p| crate::cost::month(p).is_some())
        .ok_or_else(|| Problem::invalid("period (YYYY-MM) is required"))?;
    let fx = fx(&svc)?;
    if svc.statement_key.ephemeral && svc.settings.env != "dev" {
        return Err(Problem::new(
            Code::Unsupported,
            format!(
                "cost statements need {} outside dev (spec 018 §2.4): an ephemeral key signs nothing a caller can pin",
                svc.settings.statement_key_env
            ),
        ));
    }
    let statement = crate::cost::statement(&svc, &c.caller, &tenant, &period, fx)
        .await
        .map_err(|e| cost_unavailable(&e))?;
    Ok(json(StatusCode::OK, &statement))
}
