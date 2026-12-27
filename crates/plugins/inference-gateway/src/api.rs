//! The Inference control API v1 routes (IG §3.2) on the platform listener.

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use ever_one_audit::Entry;
use ever_one_core::Principal;
use ever_one_platform_api::CallerIdentity;
use ever_one_platform_api::ids::{request_hash, valid_id, valid_slug};
use ever_one_platform_api::inference::{
    InferenceClientPolicy, InferenceClientPolicyView, InferenceGroupPolicy,
    InferenceGroupPolicyView, InferenceTenantPolicy, InferenceTenantPolicyView,
};
use ever_one_platform_api::server::{Caller, IdempotencyKey, Subject, json, parse_body};
use ever_one_platform_api::{Code, Problem};
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::{PgConnection, Row as _};
use time::OffsetDateTime;

use crate::{Outcome, Service, control};

pub(crate) type Svc = Arc<Service>;

/// Every route of the Inference control API v1.
pub(crate) fn router(svc: Svc) -> Router {
    Router::new()
        .route("/control/v1/openapi.json", get(openapi))
        .route(
            "/control/v1/tenants/{tenant_id}/policy",
            get(get_tenant_policy).put(put_tenant_policy),
        )
        .route(
            "/control/v1/tenants/{tenant_id}/clients/{client_id}/policy",
            get(get_client_policy).put(put_client_policy),
        )
        .route(
            "/control/v1/tenants/{tenant_id}/groups/{group_id}/policy",
            get(get_group_policy).put(put_group_policy),
        )
        .route(
            "/control/v1/tenants/{tenant_id}/statements",
            get(control::statements),
        )
        .route(
            "/control/v1/instances/{instance_id}",
            put(control::register).delete(control::deregister),
        )
        .route(
            "/control/v1/instances/{instance_id}/budget-override",
            post(control::budget_override),
        )
        .route(
            "/control/v1/instances/{instance_id}/capture",
            post(control::capture),
        )
        .route("/control/v1/activity", post(control::activity))
        .route("/control/v1/kill", post(control::kill))
        .route("/control/v1/kill/{kill_id}", delete(control::lift))
        .route("/control/v1/usage", get(control::usage))
        .route("/control/v1/usage/hourly", get(control::usage_hourly))
        .route("/control/v1/health", get(control::health))
        .route("/control/v1/events", get(control::events))
        .layer(middleware::from_fn_with_state(svc.clone(), registered))
        .with_state(svc)
}

async fn registered(State(svc): State<Svc>, request: Request, next: Next) -> Response {
    let Some(identity) = request.extensions().get::<CallerIdentity>() else {
        return Problem::unauthorized("a client certificate from Ever One's caller CA is required")
            .into_response();
    };
    if !svc.settings.callers.contains(&identity.caller) {
        return Problem::forbidden(format!(
            "caller `{}` is not registered with the inference gateway (spec 014 decision 7)",
            identity.caller
        ))
        .into_response();
    }
    next.run(request).await
}

async fn openapi() -> Response {
    json(
        StatusCode::OK,
        &ever_one_platform_api::openapi::inference_control_v1(),
    )
}

pub(crate) fn no_tenant(tenant: &str) -> Problem {
    Problem::not_found(format!("no inference tenant `{tenant}` for this caller"))
}

pub(crate) async fn tenant_exists(
    conn: &mut PgConnection,
    caller: &str,
    tenant: &str,
) -> Result<bool, Problem> {
    sqlx::query("SELECT 1 FROM p_inference_gateway.tenants WHERE caller = $1 AND tenant_id = $2")
        .bind(caller)
        .bind(tenant)
        .fetch_optional(conn)
        .await
        .map(|r| r.is_some())
        .map_err(|e| Service::db(&e))
}

/// The three policy layers the caller sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    Tenant,
    Client,
    Group,
}

impl Scope {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Tenant => "tenant",
            Self::Client => "client",
            Self::Group => "group",
        }
    }
}

pub(crate) async fn read_layer(
    conn: &mut PgConnection,
    caller: &str,
    tenant: &str,
    scope: Scope,
    id: &str,
) -> Result<Option<(Value, u64, OffsetDateTime)>, Problem> {
    let row = sqlx::query(
        "SELECT policy, version, updated_at FROM p_inference_gateway.policies
          WHERE caller = $1 AND tenant_id = $2 AND scope = $3 AND scope_id = $4",
    )
    .bind(caller)
    .bind(tenant)
    .bind(scope.as_str())
    .bind(id)
    .fetch_optional(conn)
    .await
    .map_err(|e| Service::db(&e))?;
    row.map(|row| {
        let version: i64 = row.try_get("version")?;
        Ok((
            row.try_get("policy")?,
            u64::try_from(version).unwrap_or_default(),
            row.try_get("updated_at")?,
        ))
    })
    .transpose()
    .map_err(|e: sqlx::Error| Service::db(&e))
}

pub(crate) fn decode<T: DeserializeOwned>(value: Value) -> Result<T, Problem> {
    serde_json::from_value(value).map_err(|error| {
        tracing::error!(%error, "inference-gateway: a stored policy no longer decodes");
        Problem::internal()
    })
}

async fn get_tenant_policy(
    State(svc): State<Svc>,
    Caller(c): Caller,
    Path(tenant): Path<String>,
) -> Result<Response, Problem> {
    let mut conn = svc.pool.acquire().await.map_err(|e| Service::db(&e))?;
    let (policy, version, updated_at) =
        read_layer(&mut conn, &c.caller, &tenant, Scope::Tenant, "")
            .await?
            .ok_or_else(|| no_tenant(&tenant))?;
    let mut policy: InferenceTenantPolicy = decode(policy)?;
    policy.version = Some(version);
    Ok(json(
        StatusCode::OK,
        &InferenceTenantPolicyView {
            tenant_id: tenant,
            policy,
            version,
            updated_at,
        },
    ))
}

async fn get_client_policy(
    State(svc): State<Svc>,
    Caller(c): Caller,
    Path((tenant, client)): Path<(String, String)>,
) -> Result<Response, Problem> {
    let mut conn = svc.pool.acquire().await.map_err(|e| Service::db(&e))?;
    if !tenant_exists(&mut conn, &c.caller, &tenant).await? {
        return Err(no_tenant(&tenant));
    }
    let (policy, version, updated_at) =
        read_layer(&mut conn, &c.caller, &tenant, Scope::Client, &client)
            .await?
            .ok_or_else(|| {
                Problem::not_found(format!("no inference policy for client `{client}`"))
            })?;
    let mut policy: InferenceClientPolicy = decode(policy)?;
    policy.version = Some(version);
    Ok(json(
        StatusCode::OK,
        &InferenceClientPolicyView {
            tenant_id: tenant,
            client_id: client,
            policy,
            version,
            updated_at,
        },
    ))
}

async fn get_group_policy(
    State(svc): State<Svc>,
    Caller(c): Caller,
    Path((tenant, group)): Path<(String, String)>,
) -> Result<Response, Problem> {
    let mut conn = svc.pool.acquire().await.map_err(|e| Service::db(&e))?;
    if !tenant_exists(&mut conn, &c.caller, &tenant).await? {
        return Err(no_tenant(&tenant));
    }
    let (policy, version, updated_at) =
        read_layer(&mut conn, &c.caller, &tenant, Scope::Group, &group)
            .await?
            .ok_or_else(|| {
                Problem::not_found(format!("no inference policy for group `{group}`"))
            })?;
    let mut policy: InferenceGroupPolicy = decode(policy)?;
    policy.version = Some(version);
    Ok(json(
        StatusCode::OK,
        &InferenceGroupPolicyView {
            tenant_id: tenant,
            group_id: group,
            policy,
            version,
            updated_at,
        },
    ))
}

fn non_negative(name: &str, value: Option<Decimal>) -> Result<(), Problem> {
    if value.is_some_and(|v| v.is_sign_negative()) {
        return Err(Problem::invalid(format!("{name} cannot be negative")));
    }
    Ok(())
}

fn names(name: &str, list: Option<&Vec<String>>) -> Result<(), Problem> {
    if let Some(bad) = list
        .into_iter()
        .flatten()
        .find(|x| x.is_empty() || x.len() > 128 || x.chars().any(char::is_whitespace))
    {
        return Err(Problem::invalid(format!("{name}: `{bad}` is not a name")));
    }
    Ok(())
}

/// Writes one layer and audits it; the tenant layer creates the tenant (IG §3.2).
#[allow(
    clippy::too_many_arguments,
    reason = "the layer's address, its precondition and its body, each once"
)]
async fn write_layer(
    conn: &mut PgConnection,
    caller: &str,
    tenant: &str,
    scope: Scope,
    id: &str,
    wanted_version: Option<u64>,
    mut policy: Value,
    subject: Option<&str>,
) -> Result<(u64, OffsetDateTime), Problem> {
    if scope == Scope::Tenant {
        sqlx::query("INSERT INTO p_inference_gateway.tenants (caller, tenant_id) VALUES ($1, $2) ON CONFLICT DO NOTHING")
            .bind(caller)
            .bind(tenant)
            .execute(&mut *conn)
            .await
            .map_err(|e| Service::db(&e))?;
    }
    // Serialises writes to this tenant, so the version check below sees the committed layer.
    let locked = sqlx::query(
        "SELECT 1 FROM p_inference_gateway.tenants WHERE caller = $1 AND tenant_id = $2 FOR UPDATE",
    )
    .bind(caller)
    .bind(tenant)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| Service::db(&e))?;
    if locked.is_none() {
        return Err(no_tenant(tenant));
    }
    if let Some(wanted) = wanted_version {
        let have = read_layer(conn, caller, tenant, scope, id)
            .await?
            .map_or(0, |(_, v, _)| v);
        if wanted != have {
            return Err(Problem::new(
                Code::Conflict,
                format!("the policy is at version {have}, not {wanted}"),
            )
            .reason("version_mismatch"));
        }
    }
    if let Some(object) = policy.as_object_mut() {
        object.remove("version");
    }
    let row = sqlx::query(
        "INSERT INTO p_inference_gateway.policies (caller, tenant_id, scope, scope_id, policy, version)
         VALUES ($1, $2, $3, $4, $5, 1)
         ON CONFLICT (caller, tenant_id, scope, scope_id)
         DO UPDATE SET policy = EXCLUDED.policy, version = p_inference_gateway.policies.version + 1, updated_at = now()
         RETURNING version, updated_at",
    )
    .bind(caller)
    .bind(tenant)
    .bind(scope.as_str())
    .bind(id)
    .bind(&policy)
    .fetch_one(&mut *conn)
    .await
    .map_err(|e| Service::db(&e))?;
    let version: i64 = row.try_get("version").map_err(|e| Service::db(&e))?;
    let updated_at: OffsetDateTime = row.try_get("updated_at").map_err(|e| Service::db(&e))?;
    let version = u64::try_from(version).unwrap_or_default();
    let entry = Entry::new(&Principal::System, "inference-gateway.policy_set")
        .target(format!("{caller}/{tenant}"))
        .data(json!({ "caller": caller, "tenant_id": tenant, "scope": scope.as_str(), "scope_id": id, "subject": subject, "version": version }));
    ever_one_audit::record(conn, &entry)
        .await
        .map_err(|error| {
            tracing::error!(%error, "inference-gateway: audit");
            Problem::internal()
        })?;
    Ok((version, updated_at))
}

/// The tenant layer's request rules, checked before the idempotency key (spec 014 decision 9).
fn tenant_policy_body(tenant: &str, body: &Bytes) -> Result<InferenceTenantPolicy, Problem> {
    if !valid_id(tenant) {
        return Err(Problem::invalid(
            "tenant_id must match [A-Za-z0-9._-]{1,64}",
        ));
    }
    let policy: InferenceTenantPolicy = parse_body(body)?;
    names(
        "allowed_model_providers",
        policy.allowed_model_providers.as_ref(),
    )?;
    names("allowed_models", policy.allowed_models.as_ref())?;
    non_negative(
        "max_list_price_usd_per_mtok",
        policy.max_list_price_usd_per_mtok,
    )?;
    non_negative("daily_cap_usd", policy.daily_cap_usd)?;
    non_negative("monthly_cap_usd", policy.monthly_cap_usd)?;
    if policy.max_concurrent_requests == Some(0) {
        return Err(Problem::invalid(
            "max_concurrent_requests must be at least 1",
        ));
    }
    Ok(policy)
}

async fn put_tenant_policy(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    Subject(subject): Subject,
    Path(tenant): Path<String>,
    body: Bytes,
) -> Response {
    let policy = match tenant_policy_body(&tenant, &body) {
        Ok(policy) => policy,
        Err(problem) => return problem.into_response(),
    };
    let hash = request_hash(
        "PUT",
        &format!("/control/v1/tenants/{tenant}/policy"),
        &body,
    );
    let caller = c.caller.clone();
    svc.idempotent(
        &c.caller,
        &key,
        &hash,
        Box::new(move |conn| {
            Box::pin(async move {
                let value = serde_json::to_value(&policy).map_err(|_| Problem::internal())?;
                let (version, updated_at) = write_layer(
                    conn,
                    &caller,
                    &tenant,
                    Scope::Tenant,
                    "",
                    policy.version,
                    value,
                    subject.as_deref(),
                )
                .await?;
                let mut policy = policy;
                policy.version = Some(version);
                let view = InferenceTenantPolicyView {
                    tenant_id: tenant,
                    policy,
                    version,
                    updated_at,
                };
                Outcome::Ok((
                    StatusCode::OK,
                    serde_json::to_value(view).map_err(|_| Problem::internal())?,
                ))
            })
        }),
    )
    .await
}

/// The client layer's request rules, checked before the idempotency key (spec 014 decision 9).
fn client_policy_body(
    tenant: &str,
    client: &str,
    body: &Bytes,
) -> Result<InferenceClientPolicy, Problem> {
    if !valid_id(tenant) || !valid_id(client) {
        return Err(Problem::invalid(
            "tenant_id and client_id must match [A-Za-z0-9._-]{1,64}",
        ));
    }
    let policy: InferenceClientPolicy = parse_body(body)?;
    names(
        "allowed_model_providers",
        policy.allowed_model_providers.as_ref(),
    )?;
    if let Some(bad) = policy
        .allowed_regions
        .iter()
        .flatten()
        .find(|r| !valid_slug(r))
    {
        return Err(Problem::invalid(format!(
            "allowed_regions: `{bad}` is not a region"
        )));
    }
    non_negative("monthly_cap_usd", policy.monthly_cap_usd)?;
    Ok(policy)
}

async fn put_client_policy(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    Subject(subject): Subject,
    Path((tenant, client)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let policy = match client_policy_body(&tenant, &client, &body) {
        Ok(policy) => policy,
        Err(problem) => return problem.into_response(),
    };
    let hash = request_hash(
        "PUT",
        &format!("/control/v1/tenants/{tenant}/clients/{client}/policy"),
        &body,
    );
    let caller = c.caller.clone();
    svc.idempotent(
        &c.caller,
        &key,
        &hash,
        Box::new(move |conn| {
            Box::pin(async move {
                let value = serde_json::to_value(&policy).map_err(|_| Problem::internal())?;
                let (version, updated_at) = write_layer(
                    conn,
                    &caller,
                    &tenant,
                    Scope::Client,
                    &client,
                    policy.version,
                    value,
                    subject.as_deref(),
                )
                .await?;
                let mut policy = policy;
                policy.version = Some(version);
                let view = InferenceClientPolicyView {
                    tenant_id: tenant,
                    client_id: client,
                    policy,
                    version,
                    updated_at,
                };
                Outcome::Ok((
                    StatusCode::OK,
                    serde_json::to_value(view).map_err(|_| Problem::internal())?,
                ))
            })
        }),
    )
    .await
}

/// The group layer's request rules, checked before the idempotency key (spec 014 decision 9).
fn group_policy_body(
    tenant: &str,
    group: &str,
    body: &Bytes,
) -> Result<InferenceGroupPolicy, Problem> {
    if !valid_id(tenant) || !valid_id(group) {
        return Err(Problem::invalid(
            "tenant_id and group_id must match [A-Za-z0-9._-]{1,64}",
        ));
    }
    let policy: InferenceGroupPolicy = parse_body(body)?;
    non_negative("monthly_cap_usd", policy.monthly_cap_usd)?;
    Ok(policy)
}

async fn put_group_policy(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    Subject(subject): Subject,
    Path((tenant, group)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let policy = match group_policy_body(&tenant, &group, &body) {
        Ok(policy) => policy,
        Err(problem) => return problem.into_response(),
    };
    let hash = request_hash(
        "PUT",
        &format!("/control/v1/tenants/{tenant}/groups/{group}/policy"),
        &body,
    );
    let caller = c.caller.clone();
    svc.idempotent(
        &c.caller,
        &key,
        &hash,
        Box::new(move |conn| {
            Box::pin(async move {
                let value = serde_json::to_value(&policy).map_err(|_| Problem::internal())?;
                let (version, updated_at) = write_layer(
                    conn,
                    &caller,
                    &tenant,
                    Scope::Group,
                    &group,
                    policy.version,
                    value,
                    subject.as_deref(),
                )
                .await?;
                let mut policy = policy;
                policy.version = Some(version);
                let view = InferenceGroupPolicyView {
                    tenant_id: tenant,
                    group_id: group,
                    policy,
                    version,
                    updated_at,
                };
                Outcome::Ok((
                    StatusCode::OK,
                    serde_json::to_value(view).map_err(|_| Problem::internal())?,
                ))
            })
        }),
    )
    .await
}
