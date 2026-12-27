//! The cases. Names are stable: the real service's test lists the lifecycle cases it may skip.

use std::fmt::Debug;
use std::future::Future;
use std::time::Duration;

use ever_one_platform_api::Problem;
use ever_one_platform_api::inference::{
    CaptureRequest, InferenceClientPolicy, InferenceGroupPolicy, InferenceTenantPolicy,
    InstanceRegistration, KillRequest,
};
use ever_one_platform_api::provisioner::{
    BatchRequest, DestroyRequest, ExportComplete, ExportManifest, ExportRequest, ExportState,
    HibernateRequest, IssueIdentityRequest, MachineSpec, MachineState, StopRequest, TargetPolicy,
    TargetSpec, TenantQuota,
};
use ever_one_platform_client::{
    CapacityQuery, ClientError, MachineQuery, PlatformClient, TargetVerb, UsageQuery,
};
use rust_decimal::Decimal;
use serde_json::{Value, json};

use crate::fixture::{ADMITTED_TENANT, DEFAULT_QUOTA};
use crate::{CaseReport, Outcome, Report, Subjects, Tier};

enum Verdict {
    Fail(String),
    Skip(String),
}

type CaseResult = Result<(), Verdict>;

fn fail(message: impl Into<String>) -> Verdict {
    Verdict::Fail(message.into())
}

macro_rules! check {
    ($cond:expr, $($msg:tt)+) => {
        if !$cond {
            return Err(fail(format!($($msg)+)));
        }
    };
}

/// The call succeeded.
fn ok<T>(result: Result<T, ClientError>, what: &str) -> Result<T, Verdict> {
    result.map_err(|e| fail(format!("{what}: {e}")))
}

/// A lifecycle call: `501 not_implemented` skips the case.
fn life<T>(result: Result<T, ClientError>, what: &str) -> Result<T, Verdict> {
    match result {
        Ok(v) => Ok(v),
        Err(ClientError::Problem(p)) if p.code.as_str() == "not_implemented" => {
            Err(Verdict::Skip(format!("{what}: {}", p.detail)))
        }
        Err(e) => Err(fail(format!("{what}: {e}"))),
    }
}

/// The call failed with a problem of `code`.
fn refused<T: Debug>(
    result: Result<T, ClientError>,
    code: &str,
    what: &str,
) -> Result<Problem, Verdict> {
    match result {
        Ok(v) => Err(fail(format!("{what}: expected {code}, got {v:?}"))),
        Err(ClientError::Problem(p)) if p.code.as_str() == code => {
            if p.status != p.code.status() || p.kind != format!("urn:ever-one:platform:{code}") {
                return Err(fail(format!(
                    "{what}: the problem's status or type does not match its code: {p:?}"
                )));
            }
            Ok(p)
        }
        Err(ClientError::Problem(p)) => Err(fail(format!(
            "{what}: expected {code}, got {} ({})",
            p.code.as_str(),
            p.detail
        ))),
        Err(e) => Err(fail(format!("{what}: expected {code}, got {e}"))),
    }
}

fn spec(value: Value) -> Result<MachineSpec, Verdict> {
    serde_json::from_value(value).map_err(|e| fail(format!("the suite's machine spec: {e}")))
}

fn machine(tenant: &str, instance: &str) -> Value {
    json!({
        "instance_id": instance,
        "tenant_id": tenant,
        "client_id": "client-1",
        "labels": { "engagement": "eng-1", "agent": "test-echo", "tier": "senior" },
        "managed": true,
        "mode": "production",
        "residency": "eu",
        "machine": { "disk_gb": 80 },
        "enrollment": { "token": "etie_conformance-token-not-a-secret-000000000000", "expires_at": "2030-01-01T00:00:00Z" }
    })
}

fn policy(layer: Value) -> Result<TargetPolicy, Verdict> {
    serde_json::from_value(layer).map_err(|e| fail(format!("the suite's policy: {e}")))
}

fn quota(machines: u32) -> TenantQuota {
    TenantQuota {
        max_machines: Some(machines),
        ..TenantQuota::default()
    }
}

struct Ctx {
    run: String,
}

impl Ctx {
    fn tenant(&self, name: &str) -> String {
        format!("{}-{name}", self.run)
    }
}

async fn record(
    report: &mut Report,
    name: &'static str,
    tier: Tier,
    case: impl Future<Output = CaseResult>,
) {
    let outcome = match case.await {
        Ok(()) => Outcome::Passed,
        Err(Verdict::Fail(why)) => Outcome::Failed(why),
        Err(Verdict::Skip(why)) if tier == Tier::Lifecycle => Outcome::Skipped(why),
        Err(Verdict::Skip(why)) => {
            Outcome::Failed(format!("a core case answered not_implemented: {why}"))
        }
    };
    report.cases.push(CaseReport {
        name,
        tier,
        outcome,
    });
}

#[allow(clippy::too_many_lines, reason = "one line per case, in run order")]
pub(crate) async fn run(s: &Subjects, run_id: &str) -> Report {
    let ctx = Ctx {
        run: format!("c{}", run_id.to_ascii_lowercase()),
    };
    let mut r = Report::default();
    record(&mut r, "auth.anonymous_is_401", Tier::Core, anonymous(s)).await;
    record(
        &mut r,
        "auth.unregistered_caller_is_403",
        Tier::Core,
        stranger(s),
    )
    .await;
    record(
        &mut r,
        "routes.unknown_is_404_problem",
        Tier::Core,
        unknown_route(s),
    )
    .await;
    record(
        &mut r,
        "tenants.created_by_quota_put",
        Tier::Core,
        tenant_created(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "tenants.unknown_is_404",
        Tier::Core,
        unknown_tenant(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "quota.validated",
        Tier::Core,
        quota_validated(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "quota.version_precondition",
        Tier::Core,
        quota_version(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "idempotency.replay_and_mismatch",
        Tier::Core,
        idempotency(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "idempotency.validation_before_the_key",
        Tier::Core,
        validation_before_key(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "isolation.second_consumer_by_tenant",
        Tier::Core,
        isolation_tenant(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "isolation.second_consumer_by_quota",
        Tier::Core,
        isolation_quota(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "policy.round_trip_and_client_layer",
        Tier::Core,
        policy_round_trip(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "policy.validated",
        Tier::Core,
        policy_validated(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "targets.listed_for_the_tenant",
        Tier::Core,
        targets_listed(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "placement.capacity_chooses_by_policy",
        Tier::Core,
        capacity_chooses(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "placement.denials_carry_the_reason",
        Tier::Core,
        denials(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "machines.validated_before_quota",
        Tier::Core,
        machines_validated(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "machines.policy_before_backend",
        Tier::Core,
        policy_before_backend(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "batches.quota_counts_every_member",
        Tier::Core,
        batch_quota(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "batches.every_member_meets_its_policy",
        Tier::Core,
        batch_policy(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "inference.policy_layers",
        Tier::Core,
        inference_layers(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "inference.isolation_and_validation",
        Tier::Core,
        inference_isolation(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "inference.health_and_reads",
        Tier::Core,
        inference_reads(s, &ctx),
    )
    .await;
    record(&mut r, "documents.served", Tier::Core, documents(s)).await;
    record(
        &mut r,
        "reads.unknown_resources_are_404",
        Tier::Core,
        unknown_resources(s),
    )
    .await;
    record(
        &mut r,
        "reads.catalogue_and_events",
        Tier::Core,
        catalogue(s),
    )
    .await;
    record(
        &mut r,
        "lifecycle.machine_create_run_destroy",
        Tier::Lifecycle,
        lifecycle(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "lifecycle.export_then_destroy",
        Tier::Lifecycle,
        export_then_destroy(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "lifecycle.create_is_idempotent",
        Tier::Lifecycle,
        create_idempotent(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "lifecycle.quota_counts_machines",
        Tier::Lifecycle,
        quota_counts(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "lifecycle.batch_fan_out",
        Tier::Lifecycle,
        batch_fan_out(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "lifecycle.hibernate_needs_an_export",
        Tier::Lifecycle,
        hibernate(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "lifecycle.cost_report_and_statement",
        Tier::Lifecycle,
        costs(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "lifecycle.tenant_owned_target",
        Tier::Lifecycle,
        tenant_target(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "lifecycle.inference_registration_and_kill",
        Tier::Lifecycle,
        registration(s, &ctx),
    )
    .await;
    record(
        &mut r,
        "lifecycle.inference_capture",
        Tier::Lifecycle,
        inference_capture(s, &ctx),
    )
    .await;
    r
}

// ── core ───────────────────────────────────────────────────────────────────────────────────

async fn anonymous(s: &Subjects) -> CaseResult {
    for path in [
        "/v1/tenants/x/quota",
        "/control/v1/health",
        "/v1/openapi.json",
        "/v1/no-such-route",
    ] {
        let answer = ok(s.anonymous.raw("GET", path, None, None).await, path)?;
        check!(
            answer.status == 401,
            "{path}: expected 401 without an identity, got {}",
            answer.status
        );
        check!(
            answer.content_type.as_deref() == Some("application/problem+json"),
            "{path}: 401 must be problem+json"
        );
        check!(
            answer.body["code"] == "unauthorized" && answer.body["retryable"] == false,
            "{path}: {}",
            answer.body
        );
    }
    Ok(())
}

async fn stranger(s: &Subjects) -> CaseResult {
    refused(
        s.stranger.tenant_quota("x").await,
        "forbidden",
        "an unregistered caller on the Provisioner API",
    )?;
    refused(
        s.stranger.inference_health().await,
        "forbidden",
        "an unregistered caller on the Inference API",
    )?;
    Ok(())
}

async fn unknown_route(s: &Subjects) -> CaseResult {
    let answer = ok(
        s.a.raw("GET", "/v1/no-such-route", None, None).await,
        "GET /v1/no-such-route",
    )?;
    check!(
        answer.status == 404 && answer.body["code"] == "not_found",
        "an unknown route: {} {}",
        answer.status,
        answer.body
    );
    check!(
        answer.content_type.as_deref() == Some("application/problem+json"),
        "404 must be problem+json"
    );
    Ok(())
}

async fn tenant_created(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("main");
    let view = ok(
        s.a.put_tenant_quota(&tenant, &quota(5), None).await,
        "PUT quota",
    )?;
    let [_, running, vcpu, provisioning] = DEFAULT_QUOTA;
    check!(
        view.tenant_id == tenant && view.max_machines == 5,
        "the quota view: {view:?}"
    );
    check!(
        view.max_running == running
            && view.max_vcpu == vcpu
            && view.max_concurrent_provisioning == provisioning,
        "missing fields take the defaults: {view:?}"
    );
    check!(
        view.used.machines == 0 && view.version >= 1,
        "a new tenant uses nothing: {view:?}"
    );
    let read = ok(s.a.tenant_quota(&tenant).await, "GET quota")?;
    check!(
        read.max_machines == 5 && read.version == view.version,
        "GET reads what PUT wrote: {read:?}"
    );
    Ok(())
}

async fn unknown_tenant(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let never = ctx.tenant("never-created");
    refused(
        s.a.tenant_quota(&never).await,
        "not_found",
        "GET quota of an unknown tenant",
    )?;
    refused(
        s.a.targets(&never).await,
        "not_found",
        "GET targets of an unknown tenant",
    )?;
    refused(
        s.a.target_policy(&never).await,
        "not_found",
        "GET policy of an unknown tenant",
    )?;
    refused(
        s.a.capacity(&CapacityQuery {
            tenant_id: never,
            residency: "eu".into(),
            ..CapacityQuery::default()
        })
        .await,
        "not_found",
        "capacity for an unknown tenant",
    )?;
    Ok(())
}

async fn quota_validated(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("main");
    let negative = TenantQuota {
        max_machine_eur_month: Some(Decimal::new(-1, 0)),
        ..TenantQuota::default()
    };
    refused(
        s.a.put_tenant_quota(&tenant, &negative, None).await,
        "invalid_request",
        "a negative spend cap",
    )?;
    let answer = ok(
        s.a.raw(
            "PUT",
            "/v1/tenants/bad%20id/quota",
            Some(&json!({})),
            Some("conf-bad-id"),
        )
        .await,
        "PUT quota of a bad id",
    )?;
    check!(
        answer.status == 422 && answer.body["code"] == "invalid_request",
        "a bad tenant id: {} {}",
        answer.status,
        answer.body
    );
    let answer = ok(
        s.a.raw(
            "PUT",
            &format!("/v1/tenants/{tenant}/quota"),
            Some(&json!({ "max_machines": "many" })),
            Some(&format!("{}-bad-body", ctx.run)),
        )
        .await,
        "a malformed body",
    )?;
    check!(
        answer.status == 422 && answer.body["code"] == "invalid_request",
        "a malformed body: {} {}",
        answer.status,
        answer.body
    );
    Ok(())
}

async fn quota_version(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("main");
    let current = ok(s.a.tenant_quota(&tenant).await, "GET quota")?;
    let stale = TenantQuota {
        max_machines: Some(5),
        version: Some(current.version + 7),
        ..TenantQuota::default()
    };
    let problem = refused(
        s.a.put_tenant_quota(&tenant, &stale, None).await,
        "conflict",
        "a stale version",
    )?;
    check!(
        problem.reason.as_deref() == Some("version_mismatch"),
        "the conflict's reason: {problem:?}"
    );
    let fresh = TenantQuota {
        max_machines: Some(5),
        version: Some(current.version),
        ..TenantQuota::default()
    };
    let view = ok(
        s.a.put_tenant_quota(&tenant, &fresh, None).await,
        "PUT with the current version",
    )?;
    check!(
        view.version == current.version + 1,
        "a write bumps the version: {} → {}",
        current.version,
        view.version
    );
    Ok(())
}

async fn idempotency(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("idem");
    let key = format!("{}-idem-1", ctx.run);
    let first = ok(
        s.a.put_tenant_quota(&tenant, &quota(3), Some(&key)).await,
        "first PUT",
    )?;
    let second = ok(
        s.a.put_tenant_quota(&tenant, &quota(3), Some(&key)).await,
        "replayed PUT",
    )?;
    check!(
        first == second,
        "the same key and body replay the same answer: {first:?} vs {second:?}"
    );
    refused(
        s.a.put_tenant_quota(&tenant, &quota(4), Some(&key)).await,
        "idempotency_mismatch",
        "the same key with another body",
    )?;
    // Keys are the caller's: caller B may use the same key for its own request.
    ok(
        s.b.put_tenant_quota(&tenant, &quota(2), Some(&key)).await,
        "caller B reusing A's key",
    )?;
    let answer = ok(
        s.a.raw(
            "PUT",
            &format!("/v1/tenants/{tenant}/quota"),
            Some(&json!({})),
            None,
        )
        .await,
        "PUT without a key",
    )?;
    check!(
        answer.status == 422 && answer.body["code"] == "invalid_request",
        "a mutating request without Idempotency-Key: {} {}",
        answer.status,
        answer.body
    );
    Ok(())
}

/// Spec 014 decision 9: body validation (`422`) comes before the idempotency key, so a malformed
/// retry under a used key is `422`, not `409 idempotency_mismatch`, and nothing is stored for it.
async fn validation_before_key(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("idemv");
    let key = format!("{}-idemv-1", ctx.run);
    ok(
        s.a.put_tenant_quota(&tenant, &quota(3), Some(&key)).await,
        "first PUT",
    )?;
    let negative = TenantQuota {
        max_machine_eur_month: Some(Decimal::new(-1, 0)),
        ..TenantQuota::default()
    };
    refused(
        s.a.put_tenant_quota(&tenant, &negative, Some(&key)).await,
        "invalid_request",
        "a malformed body under a used key",
    )?;
    let fresh = format!("{}-idemv-2", ctx.run);
    refused(
        s.a.put_tenant_quota(&tenant, &negative, Some(&fresh)).await,
        "invalid_request",
        "a malformed body",
    )?;
    ok(
        s.a.put_tenant_quota(&tenant, &quota(4), Some(&fresh)).await,
        "the key of a refused malformed body is still free",
    )?;
    Ok(())
}

async fn isolation_tenant(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("main");
    refused(
        s.b.tenant_quota(&tenant).await,
        "not_found",
        "caller B reading A's tenant",
    )?;
    refused(
        s.b.targets(&tenant).await,
        "not_found",
        "caller B listing A's targets",
    )?;
    let b = ok(
        s.b.put_tenant_quota(&tenant, &quota(0), None).await,
        "caller B creating the same tenant id",
    )?;
    check!(b.max_machines == 0, "B's tenant is B's: {b:?}");
    let a = ok(
        s.a.tenant_quota(&tenant).await,
        "A's tenant after B's write",
    )?;
    check!(a.max_machines == 5, "A's tenant is untouched by B: {a:?}");
    Ok(())
}

async fn isolation_quota(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("main");
    // B's tenant (same id) has quota 0: B is refused…
    let problem = refused(
        s.b.create_machine(&spec(machine(&tenant, &format!("{}-b-1", ctx.run)))?, None)
            .await,
        "quota_exceeded",
        "caller B over its own quota",
    )?;
    check!(
        problem.scope.as_deref() == Some("tenant"),
        "the quota scope: {problem:?}"
    );
    // …and A, with the same tenant id, is not: its answer is anything but a quota refusal.
    let tenant_a = ctx.tenant("iso");
    ok(
        s.a.put_tenant_quota(&tenant_a, &quota(5), None).await,
        "A's isolation tenant",
    )?;
    match s
        .a
        .create_machine(
            &spec(machine(&tenant_a, &format!("{}-a-1", ctx.run)))?,
            None,
        )
        .await
    {
        Ok(_) => {}
        Err(ClientError::Problem(p)) if p.code.as_str() == "not_implemented" => {}
        Err(other) => {
            return Err(fail(format!(
                "caller A must not be refused by B's quota: {other}"
            )));
        }
    }
    let a = ok(s.a.tenant_quota(&tenant).await, "A's quota")?;
    let b = ok(s.b.tenant_quota(&tenant).await, "B's quota")?;
    check!(
        a.max_machines == 5 && b.max_machines == 0,
        "quotas stay per caller: A {a:?} B {b:?}"
    );
    Ok(())
}

async fn policy_round_trip(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("main");
    let wanted = policy(
        json!({ "allowed_backends": ["hetzner", "k8s"], "residency": ["eu", "eu-de"], "regions": ["eu-central"],
        "mode_overrides": { "trial": { "default_backend": "k8s" } } }),
    )?;
    let view = ok(
        s.a.put_target_policy(&tenant, &wanted, None).await,
        "PUT tenant policy",
    )?;
    check!(
        view.tenant_id == tenant && view.client_id.is_none() && view.version >= 1,
        "the policy view: {view:?}"
    );
    check!(
        view.policy.version == Some(view.version),
        "the stored policy carries its version: {view:?}"
    );
    let read = ok(s.a.target_policy(&tenant).await, "GET tenant policy")?;
    check!(
        read.policy.layer == wanted.layer && read.policy.mode_overrides == wanted.mode_overrides,
        "GET reads what PUT wrote: {read:?}"
    );
    let client = policy(json!({ "residency": ["eu-de"] }))?;
    let view = ok(
        s.a.put_client_target_policy(&tenant, "client-de", &client, None)
            .await,
        "PUT client policy",
    )?;
    check!(
        view.client_id.as_deref() == Some("client-de"),
        "the client policy view: {view:?}"
    );
    ok(
        s.a.client_target_policy(&tenant, "client-de").await,
        "GET client policy",
    )?;
    refused(
        s.a.client_target_policy(&tenant, "client-none").await,
        "not_found",
        "a client without a policy",
    )?;
    refused(
        s.a.put_client_target_policy(&ctx.tenant("nobody"), "c", &client, None)
            .await,
        "not_found",
        "a client layer for an unknown tenant",
    )?;
    // The first PUT of a tenant policy creates the tenant too (PS §2B rule 4).
    let fresh = ctx.tenant("policy-first");
    ok(
        s.a.put_target_policy(&fresh, &wanted, None).await,
        "a policy PUT creating its tenant",
    )?;
    ok(
        s.a.tenant_quota(&fresh).await,
        "the tenant a policy PUT created has a quota",
    )?;
    Ok(())
}

async fn policy_validated(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("main");
    for (bad, why) in [
        (
            json!({ "allowed_backends": ["nodes"] }),
            "the nodes backend (Q-NEW-P17)",
        ),
        (
            json!({ "allowed_backends": ["hetzner"], "default_backend": "k8s" }),
            "a default outside the allowed set",
        ),
        (
            json!({ "residency": ["mars"] }),
            "an unknown residency code",
        ),
        (
            json!({ "cost_ceiling": { "eur_per_machine_hour": "-1" } }),
            "a negative ceiling",
        ),
        (
            json!({ "mode_overrides": { "trial": { "allowed_backends": ["auto"] } } }),
            "`auto` in an override's allowed set",
        ),
    ] {
        refused(
            s.a.put_target_policy(&tenant, &policy(bad)?, None).await,
            "invalid_request",
            why,
        )?;
    }
    let current = ok(s.a.target_policy(&tenant).await, "GET policy")?;
    let mut stale = current.policy.clone();
    stale.version = Some(current.version + 3);
    let problem = refused(
        s.a.put_target_policy(&tenant, &stale, None).await,
        "conflict",
        "a stale policy version",
    )?;
    check!(
        problem.reason.as_deref() == Some("version_mismatch"),
        "{problem:?}"
    );
    Ok(())
}

async fn targets_listed(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let targets = ok(s.a.targets(&ctx.tenant("main")).await, "GET targets")?;
    let ids: Vec<&str> = targets.iter().map(|t| t.target_id.as_str()).collect();
    for id in ["conf-hetzner-eu", "conf-hetzner-us", "conf-k8s"] {
        check!(ids.contains(&id), "{id} admits every tenant: {ids:?}");
    }
    check!(
        !ids.contains(&"conf-pve"),
        "conf-pve admits only {ADMITTED_TENANT}: {ids:?}"
    );
    let k8s = targets
        .iter()
        .find(|t| t.target_id == "conf-k8s")
        .ok_or_else(|| fail("conf-k8s"))?;
    check!(
        k8s.isolation_modes == vec![ever_one_platform_api::provisioner::Isolation::Sandbox],
        "the k8s target offers the gVisor sandbox: {k8s:?}"
    );
    let hetzner = targets
        .iter()
        .find(|t| t.target_id == "conf-hetzner-eu")
        .ok_or_else(|| fail("conf-hetzner-eu"))?;
    check!(
        hetzner.isolation_modes == vec![ever_one_platform_api::provisioner::Isolation::Vm],
        "a VM backend: {hetzner:?}"
    );
    ok(
        s.a.put_tenant_quota(ADMITTED_TENANT, &quota(5), None).await,
        "the admitted tenant",
    )?;
    let admitted = ok(
        s.a.targets(ADMITTED_TENANT).await,
        "GET targets of the admitted tenant",
    )?;
    check!(
        admitted.iter().any(|t| t.target_id == "conf-pve"),
        "conf-pve for {ADMITTED_TENANT}"
    );
    Ok(())
}

fn capacity(tenant: &str) -> CapacityQuery {
    CapacityQuery {
        tenant_id: tenant.to_owned(),
        residency: "eu".into(),
        ..CapacityQuery::default()
    }
}

async fn capacity_chooses(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("main");
    let answer = ok(s.a.capacity(&capacity(&tenant)).await, "GET capacity")?;
    check!(
        answer.chosen_target_id.as_deref() == Some("conf-hetzner-eu"),
        "the default backend's target first: {answer:?}"
    );
    check!(
        answer.tenant_quota.limit == 5 && answer.tenant_quota.used == 0,
        "the tenant's headroom: {answer:?}"
    );
    let first = answer
        .candidates
        .first()
        .ok_or_else(|| fail("no candidate"))?;
    check!(
        first.est_cost_eur_hour == Some(Decimal::new(30_301, 6)),
        "a rate card prices a standard machine: {first:?}"
    );
    check!(
        answer.candidates.iter().any(|c| c.target_id == "conf-k8s"),
        "k8s is a candidate: {answer:?}"
    );
    // Trials prefer k8s through the tenant's mode override.
    let trial = ok(
        s.a.capacity(&CapacityQuery {
            mode: Some("trial".into()),
            ..capacity(&tenant)
        })
        .await,
        "GET capacity for a trial",
    )?;
    check!(
        trial.chosen_target_id.as_deref() == Some("conf-k8s"),
        "mode_overrides.trial: {trial:?}"
    );
    // The admitted tenant reaches the Proxmox pool.
    let homelab = ok(
        s.a.capacity(&CapacityQuery {
            residency: "homelab".into(),
            ..capacity(ADMITTED_TENANT)
        })
        .await,
        "capacity on the homelab pool",
    )?;
    check!(
        homelab.chosen_target_id.as_deref() == Some("conf-pve"),
        "{homelab:?}"
    );
    Ok(())
}

#[allow(clippy::too_many_lines, reason = "one block per PS §3.4 policy reason")]
async fn denials(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("main");
    let reason = |p: Problem| p.reason.unwrap_or_default();
    let p = refused(
        s.a.capacity(&CapacityQuery {
            backend: Some("proxmox".into()),
            ..capacity(&tenant)
        })
        .await,
        "policy_denied",
        "a backend the tenant does not allow",
    )?;
    check!(reason(p.clone()) == "backend_not_allowed", "{p:?}");
    let p = refused(
        s.a.capacity(&CapacityQuery {
            residency: "us-east".into(),
            ..capacity(&tenant)
        })
        .await,
        "policy_denied",
        "a residency the tenant does not allow",
    )?;
    check!(reason(p.clone()) == "residency", "{p:?}");
    ok(
        s.a.put_client_target_policy(
            &tenant,
            "c-targets",
            &policy(json!({ "allowed_targets": ["conf-hetzner-eu"] }))?,
            None,
        )
        .await,
        "client allowed_targets",
    )?;
    let p = refused(
        s.a.capacity(&CapacityQuery {
            client_id: Some("c-targets".into()),
            target_id: Some("conf-k8s".into()),
            ..capacity(&tenant)
        })
        .await,
        "policy_denied",
        "a target outside allowed_targets",
    )?;
    check!(reason(p.clone()) == "target_not_allowed", "{p:?}");
    ok(
        s.a.put_client_target_policy(
            &tenant,
            "c-north",
            &policy(json!({ "regions": ["eu-north"] }))?,
            None,
        )
        .await,
        "client regions",
    )?;
    let p = refused(
        s.a.capacity(&CapacityQuery {
            client_id: Some("c-north".into()),
            ..capacity(&tenant)
        })
        .await,
        "policy_denied",
        "no target in the client's regions",
    )?;
    check!(reason(p.clone()) == "region", "{p:?}");
    ok(
        s.a.put_client_target_policy(
            &tenant,
            "c-vm",
            &policy(json!({ "allowed_backends": ["k8s"], "k8s_isolation": "vm" }))?,
            None,
        )
        .await,
        "client VM isolation",
    )?;
    let p = refused(
        s.a.capacity(&CapacityQuery {
            client_id: Some("c-vm".into()),
            ..capacity(&tenant)
        })
        .await,
        "policy_denied",
        "VM isolation on a sandbox-only cluster",
    )?;
    check!(reason(p.clone()) == "isolation", "{p:?}");
    ok(s.a.put_client_target_policy(&tenant, "c-cheap", &policy(json!({ "allowed_backends": ["hetzner"], "cost_ceiling": { "eur_per_machine_hour": "0.01" } }))?, None).await, "client cost ceiling")?;
    let cheap = ok(
        s.a.capacity(&CapacityQuery {
            client_id: Some("c-cheap".into()),
            ..capacity(&tenant)
        })
        .await,
        "capacity under a ceiling",
    )?;
    check!(
        cheap.chosen_target_id.is_none() && cheap.candidates.iter().all(|c| !c.eligible),
        "nothing within the ceiling: {cheap:?}"
    );
    let mut over = machine(&tenant, &format!("{}-cheap-1", ctx.run));
    over["client_id"] = json!("c-cheap");
    let p = refused(
        s.a.create_machine(&spec(over)?, None).await,
        "policy_denied",
        "a machine over the cost ceiling",
    )?;
    check!(reason(p.clone()) == "cost_ceiling", "{p:?}");
    Ok(())
}

async fn machines_validated(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("main");
    let mut no_client = machine(&tenant, &format!("{}-v-1", ctx.run));
    no_client["client_id"] = Value::Null;
    refused(
        s.a.create_machine(&spec(no_client)?, None).await,
        "invalid_request",
        "production without a client",
    )?;
    let mut no_engagement = machine(&tenant, &format!("{}-v-2", ctx.run));
    no_engagement["labels"] = json!({ "agent": "x" });
    refused(
        s.a.create_machine(&spec(no_engagement.clone())?, None)
            .await,
        "invalid_request",
        "caller A's required engagement label",
    )?;
    // B requires no label: validation passes, and B's quota of 0 refuses it next.
    refused(
        s.b.create_machine(&spec(no_engagement)?, None).await,
        "quota_exceeded",
        "B: validation passes, then the quota",
    )?;
    let mut wildcard = machine(&tenant, &format!("{}-v-3", ctx.run));
    wildcard["egress_allow"] =
        json!({ "version": 1, "hosts": ["*.example.com"], "signature": "x" });
    refused(
        s.a.create_machine(&spec(wildcard)?, None).await,
        "invalid_request",
        "a wildcard egress host",
    )?;
    let answer = ok(
        s.a.raw(
            "POST",
            "/v1/machines",
            Some(&json!({ "instance_id": "x" })),
            Some(&format!("{}-v-4", ctx.run)),
        )
        .await,
        "a body without tenant_id",
    )?;
    check!(
        answer.status == 422 && answer.body["code"] == "invalid_request",
        "a request without tenant_id: {} {}",
        answer.status,
        answer.body
    );
    refused(
        s.a.create_machine(&spec(machine(&ctx.tenant("never-created"), "x"))?, None)
            .await,
        "not_found",
        "a machine for an unknown tenant",
    )?;
    Ok(())
}

async fn policy_before_backend(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("main");
    let mut proxmox = machine(&tenant, &format!("{}-p-1", ctx.run));
    proxmox["backend"] = json!("proxmox");
    let p = refused(
        s.a.create_machine(&spec(proxmox)?, None).await,
        "policy_denied",
        "a backend outside the policy",
    )?;
    check!(p.reason.as_deref() == Some("backend_not_allowed"), "{p:?}");
    Ok(())
}

async fn batch_quota(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("batchq");
    ok(
        s.a.put_tenant_quota(&tenant, &quota(3), None).await,
        "a tenant with 3 machines",
    )?;
    let items = (0..4)
        .map(|i| spec(machine(&tenant, &format!("{}-bq-{i}", ctx.run))))
        .collect::<Result<Vec<_>, _>>()?;
    let batch = BatchRequest {
        group_id: format!("{}-team", ctx.run),
        mode: "best_effort".into(),
        same_target: true,
        items,
    };
    let p = refused(
        s.a.create_batch(&batch, None).await,
        "quota_exceeded",
        "a batch larger than the quota",
    )?;
    check!(p.scope.as_deref() == Some("tenant"), "{p:?}");
    Ok(())
}

/// PS §7.10: every member of a batch is admitted under its own client policy, not the first's.
async fn batch_policy(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("batchp");
    ok(
        s.a.put_tenant_quota(&tenant, &quota(5), None).await,
        "a tenant",
    )?;
    ok(
        s.a.put_client_target_policy(
            &tenant,
            "c-de",
            &policy(json!({ "residency": ["eu-de"] }))?,
            None,
        )
        .await,
        "a client limited to eu-de",
    )?;
    let first = machine(&tenant, &format!("{}-bp-0", ctx.run));
    let mut second = machine(&tenant, &format!("{}-bp-1", ctx.run));
    second["client_id"] = json!("c-de");
    let batch = BatchRequest {
        group_id: format!("{}-team-p", ctx.run),
        mode: "best_effort".into(),
        same_target: true,
        items: vec![spec(first)?, spec(second)?],
    };
    let p = refused(
        s.a.create_batch(&batch, None).await,
        "policy_denied",
        "a member whose client policy refuses the batch's residency",
    )?;
    check!(p.reason.as_deref() == Some("residency"), "{p:?}");
    Ok(())
}

async fn inference_layers(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("main");
    let tenant_policy = InferenceTenantPolicy {
        allowed_model_providers: Some(vec!["anthropic".into(), "openai".into()]),
        monthly_cap_usd: Some(Decimal::new(2000, 0)),
        max_concurrent_requests: Some(50),
        ..InferenceTenantPolicy::default()
    };
    let view = ok(
        s.a.put_inference_tenant_policy(&tenant, &tenant_policy, None)
            .await,
        "PUT inference tenant policy",
    )?;
    check!(
        view.version >= 1 && view.policy.monthly_cap_usd == Some(Decimal::new(2000, 0)),
        "{view:?}"
    );
    let read = ok(
        s.a.inference_tenant_policy(&tenant).await,
        "GET inference tenant policy",
    )?;
    check!(
        read.policy.allowed_model_providers == tenant_policy.allowed_model_providers,
        "{read:?}"
    );
    let client = InferenceClientPolicy {
        allowed_regions: Some(vec!["eu-strict".into()]),
        no_training: true,
        ..InferenceClientPolicy::default()
    };
    ok(
        s.a.put_inference_client_policy(&tenant, "client-1", &client, None)
            .await,
        "PUT client layer",
    )?;
    ok(
        s.a.inference_client_policy(&tenant, "client-1").await,
        "GET client layer",
    )?;
    let group = InferenceGroupPolicy {
        monthly_cap_usd: Some(Decimal::new(300, 0)),
        version: None,
    };
    ok(
        s.a.put_inference_group_policy(&tenant, "eng-1", &group, None)
            .await,
        "PUT group layer",
    )?;
    ok(
        s.a.inference_group_policy(&tenant, "eng-1").await,
        "GET group layer",
    )?;
    refused(
        s.a.inference_group_policy(&tenant, "eng-none").await,
        "not_found",
        "a group without a policy",
    )?;
    Ok(())
}

async fn inference_isolation(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("main");
    refused(
        s.b.inference_tenant_policy(&tenant).await,
        "not_found",
        "caller B reading A's inference tenant",
    )?;
    refused(
        s.b.put_inference_client_policy(
            &tenant,
            "client-1",
            &InferenceClientPolicy::default(),
            None,
        )
        .await,
        "not_found",
        "caller B writing under A's tenant",
    )?;
    let negative = InferenceTenantPolicy {
        daily_cap_usd: Some(Decimal::new(-5, 0)),
        ..InferenceTenantPolicy::default()
    };
    refused(
        s.a.put_inference_tenant_policy(&tenant, &negative, None)
            .await,
        "invalid_request",
        "a negative cap",
    )?;
    let zero = InferenceTenantPolicy {
        max_concurrent_requests: Some(0),
        ..InferenceTenantPolicy::default()
    };
    refused(
        s.a.put_inference_tenant_policy(&tenant, &zero, None).await,
        "invalid_request",
        "zero concurrency",
    )?;
    let current = ok(s.a.inference_tenant_policy(&tenant).await, "GET")?;
    let stale = InferenceTenantPolicy {
        version: Some(current.version + 9),
        ..InferenceTenantPolicy::default()
    };
    let p = refused(
        s.a.put_inference_tenant_policy(&tenant, &stale, None).await,
        "conflict",
        "a stale inference policy version",
    )?;
    check!(p.reason.as_deref() == Some("version_mismatch"), "{p:?}");
    Ok(())
}

async fn inference_reads(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let health = ok(s.a.inference_health().await, "GET health")?;
    check!(health.status == "ok", "{health:?}");
    refused(
        s.a.usage(&UsageQuery::default()).await,
        "invalid_request",
        "usage without tenant_id or instance_id",
    )?;
    ok(
        s.a.usage(&UsageQuery {
            tenant_id: Some(ctx.tenant("main")),
            ..UsageQuery::default()
        })
        .await,
        "usage of a tenant",
    )?;
    refused(
        s.a.usage(&UsageQuery {
            tenant_id: Some(ctx.tenant("never-created")),
            ..UsageQuery::default()
        })
        .await,
        "not_found",
        "usage of an unknown tenant",
    )?;
    ok(
        s.a.usage_hourly(&ctx.tenant("main"), None).await,
        "hourly usage",
    )?;
    ok(s.a.inference_events(None, 0).await, "inference events")?;
    Ok(())
}

async fn documents(s: &Subjects) -> CaseResult {
    let provisioner = ok(s.a.provisioner_openapi().await, "GET /v1/openapi.json")?;
    check!(
        provisioner["info"]["version"] == ever_one_platform_api::openapi::VERSION
            && provisioner["paths"]["/v1/tenants/{tenant_id}/quota"].is_object(),
        "the Provisioner API document"
    );
    let inference = ok(
        s.a.raw("GET", "/control/v1/openapi.json", None, None).await,
        "GET /control/v1/openapi.json",
    )?;
    check!(
        inference.status == 200
            && inference.body["paths"]["/control/v1/tenants/{tenant_id}/policy"].is_object(),
        "the Inference API document"
    );
    Ok(())
}

async fn unknown_resources(s: &Subjects) -> CaseResult {
    refused(
        s.a.machine("mch_conformance_none").await,
        "not_found",
        "an unknown machine",
    )?;
    refused(
        s.a.export("exp_conformance_none").await,
        "not_found",
        "an unknown export",
    )?;
    refused(
        s.a.job("pjob_conformance_none").await,
        "not_found",
        "an unknown job",
    )?;
    refused(
        s.a.batch("bat_conformance_none").await,
        "not_found",
        "an unknown batch",
    )?;
    refused(
        s.a.start_machine("mch_conformance_none", None).await,
        "not_found",
        "a verb on an unknown machine",
    )?;
    Ok(())
}

async fn catalogue(s: &Subjects) -> CaseResult {
    ok(s.a.images().await, "GET images")?;
    ok(s.a.runtime_releases().await, "GET runtime releases")?;
    let page = ok(s.a.events(None, 0).await, "GET events")?;
    check!(!page.cursor.is_empty(), "an events page has a cursor");
    let again = ok(
        s.a.events(Some(&page.cursor), 0).await,
        "GET events after the cursor",
    )?;
    check!(
        again
            .events
            .iter()
            .all(|e| !page.events.iter().any(|f| f.id == e.id)),
        "a cursor moves forward: nothing is delivered twice after it"
    );
    ok(s.a.machines(&MachineQuery::default()).await, "GET machines")?;
    Ok(())
}

// ── lifecycle ──────────────────────────────────────────────────────────────────────────────

fn csr() -> Result<String, Verdict> {
    let key = rcgen::KeyPair::generate().map_err(|e| fail(e.to_string()))?;
    rcgen::CertificateParams::new(Vec::<String>::new())
        .and_then(|p| p.serialize_request(&key))
        .and_then(|r| r.pem())
        .map_err(|e| fail(e.to_string()))
}

async fn running(
    client: &PlatformClient,
    id: &str,
) -> Result<ever_one_platform_api::provisioner::MachineView, Verdict> {
    reaches(client, id, MachineState::Running).await
}

/// Every event of the caller, page by page (an implementation keeps history: one page may not
/// reach this run's events).
async fn all_events(
    client: &PlatformClient,
) -> Result<ever_one_platform_api::provisioner::EventPage, Verdict> {
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = ok(client.events(cursor.as_deref(), 0).await, "events")?;
        if page.events.is_empty() {
            return Ok(ever_one_platform_api::provisioner::EventPage {
                events: all,
                cursor: page.cursor,
            });
        }
        all.extend(page.events);
        cursor = Some(page.cursor);
    }
}

/// [`all_events`] once `kind` is listed for `machine` (≤ 60 s): an implementation lists an event only
/// when no older transaction is open, so one just written can come a little later.
async fn events_with(
    client: &PlatformClient,
    kind: &str,
    machine: &str,
) -> Result<ever_one_platform_api::provisioner::EventPage, Verdict> {
    for _ in 0..600 {
        let page = all_events(client).await?;
        let listed = page
            .events
            .iter()
            .any(|e| e.kind == kind && e.machine_id.as_deref() == Some(machine));
        if listed {
            return Ok(page);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    all_events(client).await
}

/// Waits (≤ 60 s) for a machine to reach `state` (a lifecycle verb answers `202`, its job runs after).
async fn reaches(
    client: &PlatformClient,
    id: &str,
    state: MachineState,
) -> Result<ever_one_platform_api::provisioner::MachineView, Verdict> {
    for _ in 0..600 {
        let view = ok(client.machine(id).await, "GET machine")?;
        if view.state == state {
            return Ok(view);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(fail(format!("machine {id} never reached {state:?}")))
}

#[allow(
    clippy::too_many_lines,
    reason = "one machine's whole life, step by step"
)]
async fn lifecycle(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("life");
    ok(
        s.a.put_tenant_quota(&tenant, &quota(5), None).await,
        "tenant",
    )?;
    let instance = format!("{}-life-1", ctx.run);
    let accepted = life(
        s.a.create_machine(&spec(machine(&tenant, &instance))?, None)
            .await,
        "POST /v1/machines",
    )?;
    check!(
        accepted.machine_id.starts_with("mch_") && accepted.pjob_id.starts_with("pjob_"),
        "{accepted:?}"
    );
    let id = accepted.machine_id;
    let view = running(&s.a, &id).await?;
    check!(
        view.instance_id == instance
            && view.tenant_id == tenant
            && view.target_id == "conf-hetzner-eu"
            && view.isolation == ever_one_platform_api::provisioner::Isolation::Vm,
        "{view:?}"
    );
    refused(
        s.b.machine(&id).await,
        "not_found",
        "caller B reading A's machine",
    )?;
    let listed = ok(
        s.a.machines(&MachineQuery {
            instance_id: Some(instance.clone()),
            ..MachineQuery::default()
        })
        .await,
        "list by instance",
    )?;
    check!(
        listed.items.iter().any(|m| m.machine_id == id),
        "listed by instance"
    );
    let material = life(
        s.a.issue_identity(
            &id,
            &IssueIdentityRequest {
                csr: csr()?,
                provider_server_id: view.provider_server_id.clone().unwrap_or_default(),
                source_ip: None,
                image_version: "2026.10".into(),
                boot_id: "boot-1".into(),
                host_facts: json!({}),
                reenroll: false,
            },
            None,
        )
        .await,
        ":issue-identity",
    )?;
    check!(
        material.client_cert.contains("BEGIN CERTIFICATE")
            && material.bao_role == format!("instance-{instance}"),
        "the identity material"
    );
    let events = events_with(&s.a, "machine.identity_issued", &id).await?;
    for kind in [
        "machine.creating",
        "machine.running",
        "machine.identity_issued",
    ] {
        check!(
            events
                .events
                .iter()
                .any(|e| e.kind == kind && e.machine_id.as_deref() == Some(id.as_str())),
            "{kind} for {id}"
        );
    }
    check!(
        events
            .events
            .iter()
            .all(|e| e.tenant_id != ctx.tenant("never-created")),
        "events are the caller's"
    );
    life(
        s.a.stop_machine(
            &id,
            &StopRequest {
                mode: "graceful".into(),
                timeout_s: 90,
            },
            None,
        )
        .await,
        ":stop",
    )?;
    reaches(&s.a, &id, MachineState::Stopped).await?;
    life(s.a.start_machine(&id, None).await, ":start")?;
    running(&s.a, &id).await?;
    let destroy = |export_id: Option<String>, approvals: Vec<String>| DestroyRequest {
        reason: "offboarding".into(),
        approval_refs: approvals,
        export_id,
        mode: "archive".into(),
    };
    let p = refused(
        s.a.destroy_machine(&id, &destroy(None, vec!["apr-1".into()]), None)
            .await,
        "protected",
        "an archive destroy without a verified export",
    )?;
    check!(p.reason.as_deref() == Some("export_not_verified"), "{p:?}");
    Ok(())
}

/// A small workspace packed with the shared format crate (spec 019 decision 21): what a runtime
/// uploads, so every implementation verifies a real export.
fn packed(
    recipient: &str,
    run: &str,
) -> Result<(ever_one_workspace_export::Manifest, Vec<u8>), Verdict> {
    let dir = std::env::temp_dir().join(format!(
        "ever-conformance-export-{run}-{}",
        ulid::Ulid::new()
    ));
    let write = |rel: &str, body: &[u8]| -> Result<(), Verdict> {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap_or(&dir)).map_err(|e| fail(e.to_string()))?;
        std::fs::write(path, body).map_err(|e| fail(e.to_string()))
    };
    write("workspace/acme/api/README.md", b"# api\n")?;
    write("workspace/acme/api/src/main.rs", b"fn main() {}\n")?;
    write("memory/brief.md", b"the brief\n")?;
    let roots = vec![
        ever_one_workspace_export::Root::new("workspace", dir.join("workspace")),
        ever_one_workspace_export::Root::new("memory", dir.join("memory")),
    ];
    let packed = ever_one_workspace_export::pack(&roots, recipient, Vec::new())
        .map_err(|e| fail(format!("pack: {e}")));
    let _ = std::fs::remove_dir_all(&dir);
    packed
}

/// Uploads `bytes` to an export's URLs, `part_size` per URL, as a runtime does.
async fn upload(
    plan: &ever_one_platform_api::provisioner::UploadPlan,
    bytes: &[u8],
) -> Result<(), Verdict> {
    let http = reqwest::Client::new();
    let size = usize::try_from(plan.part_size).unwrap_or(usize::MAX).max(1);
    for (n, chunk) in bytes.chunks(size).enumerate() {
        let url = plan
            .urls
            .get(n)
            .ok_or_else(|| fail("the export has fewer upload URLs than parts"))?;
        let r = http
            .put(url)
            .body(chunk.to_vec())
            .send()
            .await
            .map_err(|e| fail(format!("upload: {}", e.without_url())))?;
        if !r.status().is_success() {
            return Err(fail(format!("upload part {}: {}", n + 1, r.status())));
        }
    }
    Ok(())
}

fn contract(m: &ever_one_workspace_export::Manifest) -> ExportManifest {
    ExportManifest {
        file_count: m.file_count,
        bytes: m.bytes,
        sha256_tar: m.sha256_tar.clone(),
        sha256_ciphertext: m.sha256_ciphertext.clone(),
        git_heads: m.git_heads.clone(),
        skipped: m.skipped,
        format: m.format.clone(),
    }
}

/// Waits (≤ 30 s) for an export's verification to end.
async fn verified(
    client: &PlatformClient,
    id: &str,
) -> Result<ever_one_platform_api::provisioner::ExportView, Verdict> {
    for _ in 0..600 {
        let view = ok(client.export(id).await, "GET export")?;
        if matches!(view.state, ExportState::Verified | ExportState::Failed) {
            return Ok(view);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(fail(format!("export {id} was never verified or failed")))
}

/// Exports and the archive destroy they allow (spec 019: a real export, verified by the
/// implementation itself; a lying manifest fails and its destroy is refused).
#[allow(
    clippy::too_many_lines,
    reason = "one export's life and the destroy it allows"
)]
async fn export_then_destroy(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("life");
    ok(
        s.a.put_tenant_quota(&tenant, &quota(5), None).await,
        "tenant",
    )?;
    let instance = format!("{}-export-1", ctx.run);
    let accepted = life(
        s.a.create_machine(&spec(machine(&tenant, &instance))?, None)
            .await,
        "POST /v1/machines",
    )?;
    let id = accepted.machine_id;
    running(&s.a, &id).await?;
    let destroy = |export_id: Option<String>, approvals: Vec<String>| DestroyRequest {
        reason: "offboarding".into(),
        approval_refs: approvals,
        export_id,
        mode: "archive".into(),
    };
    let export = life(
        s.a.create_export(
            &id,
            &ExportRequest {
                reason: "offboarding".into(),
                retention_days: 30,
            },
            None,
        )
        .await,
        "POST exports",
    )?;
    refused(
        s.a.create_export(
            &id,
            &ExportRequest {
                reason: "offboarding".into(),
                retention_days: 365,
            },
            None,
        )
        .await,
        "invalid_request",
        "retention outside 7–180",
    )?;
    let recipient = export
        .recipient
        .clone()
        .ok_or_else(|| fail("ExportCreated.recipient is missing (platform API 1.1.0)"))?;
    check!(
        ever_one_workspace_export::valid_recipient(&recipient),
        "the recipient is an age key"
    );
    let (manifest, bytes) = packed(&recipient, &ctx.run)?;
    refused(
        s.a.complete_export(
            &export.export_id,
            &ExportComplete {
                manifest: contract(&manifest),
            },
            None,
        )
        .await,
        "invalid_request",
        ":complete before anything was uploaded",
    )?;
    upload(&export.upload, &bytes).await?;
    let done = life(
        s.a.complete_export(
            &export.export_id,
            &ExportComplete {
                manifest: contract(&manifest),
            },
            None,
        )
        .await,
        ":complete",
    )?;
    check!(
        matches!(done.state, ExportState::Verifying | ExportState::Verified),
        "{done:?}"
    );
    let good = verified(&s.a, &export.export_id).await?;
    check!(
        good.state == ExportState::Verified
            && good.file_count == Some(manifest.file_count)
            && good.bytes == Some(manifest.bytes)
            && good.sha256_tar.as_deref() == Some(manifest.sha256_tar.as_str())
            && good.sha256_ciphertext.as_deref() == Some(manifest.sha256_ciphertext.as_str()),
        "the implementation's own figures: {good:?}"
    );
    // Known-bad control: a manifest that under-counts the files fails, and its destroy is refused.
    let lying = life(
        s.a.create_export(
            &id,
            &ExportRequest {
                reason: "offboarding".into(),
                retention_days: 30,
            },
            None,
        )
        .await,
        "POST exports (second)",
    )?;
    upload(&lying.upload, &bytes).await?;
    let mut under = contract(&manifest);
    under.file_count -= 1;
    life(
        s.a.complete_export(&lying.export_id, &ExportComplete { manifest: under }, None)
            .await,
        ":complete (lying)",
    )?;
    let failed = verified(&s.a, &lying.export_id).await?;
    check!(
        failed.state == ExportState::Failed && failed.failed_check.as_deref() == Some("file_count"),
        "a manifest that under-counts files fails: {failed:?}"
    );
    let p = refused(
        s.a.destroy_machine(
            &id,
            &destroy(Some(lying.export_id.clone()), vec!["apr-1".into()]),
            None,
        )
        .await,
        "protected",
        "an archive destroy naming a failed export",
    )?;
    check!(p.reason.as_deref() == Some("export_not_verified"), "{p:?}");
    let listed = ok(
        s.a.instance_exports(&instance).await,
        "exports of the instance",
    )?;
    check!(
        listed.iter().any(|e| e.export_id == export.export_id)
            && listed.iter().any(|e| e.export_id == lying.export_id),
        "both exports are listed"
    );
    life(
        s.a.destroy_machine(
            &id,
            &destroy(Some(export.export_id.clone()), vec!["apr-1".into()]),
            None,
        )
        .await,
        ":destroy",
    )?;
    reaches(&s.a, &id, MachineState::Deleted).await?;
    let events = events_with(&s.a, "machine.destroyed", &id).await?;
    check!(
        events.events.iter().any(|e| e.kind == "machine.destroyed"
            && e.machine_id.as_deref() == Some(id.as_str())
            && e.data["export_id"] == export.export_id.as_str()),
        "machine.destroyed names the export"
    );
    for (kind, export_id) in [
        ("export.verified", &export.export_id),
        ("export.failed", &lying.export_id),
    ] {
        check!(
            events
                .events
                .iter()
                .any(|e| e.kind == kind && e.data["export_id"] == export_id.as_str()),
            "{kind}"
        );
    }
    Ok(())
}

async fn create_idempotent(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("life");
    let key = format!("{}-create-1", ctx.run);
    let body = spec(machine(&tenant, &format!("{}-idem-m", ctx.run)))?;
    let first = life(
        s.a.create_machine(&body, Some(&key)).await,
        "POST /v1/machines",
    )?;
    let second = ok(
        s.a.create_machine(&body, Some(&key)).await,
        "the same key again",
    )?;
    check!(
        first.machine_id == second.machine_id && first.pjob_id == second.pjob_id,
        "the same pjob_id (PS §2A.2): {first:?} {second:?}"
    );
    let other = spec(machine(&tenant, &format!("{}-idem-other", ctx.run)))?;
    refused(
        s.a.create_machine(&other, Some(&key)).await,
        "idempotency_mismatch",
        "the same key, another machine",
    )?;
    Ok(())
}

async fn quota_counts(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("one");
    ok(
        s.a.put_tenant_quota(&tenant, &quota(1), None).await,
        "a tenant with one machine",
    )?;
    life(
        s.a.create_machine(
            &spec(machine(&tenant, &format!("{}-one-1", ctx.run)))?,
            None,
        )
        .await,
        "the first machine",
    )?;
    let p = refused(
        s.a.create_machine(
            &spec(machine(&tenant, &format!("{}-one-2", ctx.run)))?,
            None,
        )
        .await,
        "quota_exceeded",
        "the second machine",
    )?;
    check!(p.scope.as_deref() == Some("tenant"), "{p:?}");
    let view = ok(s.a.tenant_quota(&tenant).await, "GET quota")?;
    check!(
        view.used.machines == 1,
        "the quota counts the machine: {view:?}"
    );
    Ok(())
}

async fn batch_fan_out(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("team");
    ok(
        s.a.put_tenant_quota(&tenant, &quota(5), None).await,
        "tenant",
    )?;
    let items = (0..3)
        .map(|i| spec(machine(&tenant, &format!("{}-team-{i}", ctx.run))))
        .collect::<Result<Vec<_>, _>>()?;
    let group = format!("{}-team", ctx.run);
    let accepted = life(
        s.a.create_batch(
            &BatchRequest {
                group_id: group.clone(),
                mode: "best_effort".into(),
                same_target: true,
                items,
            },
            None,
        )
        .await,
        "POST /v1/batches",
    )?;
    check!(accepted.machines.len() == 3, "{accepted:?}");
    let view = ok(s.a.batch(&accepted.batch_id).await, "GET batch")?;
    check!(
        view.group_id == group && view.members.len() == 3,
        "{view:?}"
    );
    let listed = ok(
        s.a.machines(&MachineQuery {
            group_id: Some(group),
            ..MachineQuery::default()
        })
        .await,
        "list by group",
    )?;
    check!(
        listed.items.len() == 3,
        "the batch's machines by group: {}",
        listed.items.len()
    );
    Ok(())
}

async fn hibernate(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("life");
    let accepted = life(
        s.a.create_machine(
            &spec(machine(&tenant, &format!("{}-hib-1", ctx.run)))?,
            None,
        )
        .await,
        "POST /v1/machines",
    )?;
    running(&s.a, &accepted.machine_id).await?;
    let p = refused(
        s.a.hibernate_machine(&accepted.machine_id, &HibernateRequest::default(), None)
            .await,
        "protected",
        "hibernating a VM without an export",
    )?;
    check!(p.reason.as_deref() == Some("export_not_verified"), "{p:?}");
    Ok(())
}

async fn costs(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("life");
    ok(
        s.a.cost_report(Some(&tenant), "2026-10-01", "2026-11-01")
            .await,
        "GET cost-report",
    )?;
    let statement = life(
        s.a.cost_statement(&tenant, "2026-10").await,
        "GET cost-statements",
    )?;
    check!(
        statement.tenant_id == tenant && statement.period == "2026-10",
        "{statement:?}"
    );
    Ok(())
}

async fn tenant_target(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("main");
    let spec: TargetSpec = serde_json::from_value(json!({
        "backend": "hetzner", "display_name": "our own project", "credentials": { "token": "conformance-not-a-secret" },
        "regions": ["eu-central"], "residency_codes": ["eu"], "cost_model": { "kind": "tenant_paid" }
    }))
    .map_err(|e| fail(e.to_string()))?;
    let view = life(
        s.a.put_target(&tenant, "tgt-own-1", &spec, None).await,
        "PUT tenant-owned target",
    )?;
    check!(
        view.owner == ever_one_platform_api::provisioner::TargetOwner::Tenant,
        "{view:?}"
    );
    let listed = ok(s.a.targets(&tenant).await, "GET targets")?;
    check!(
        listed.iter().any(|t| t.target_id == "tgt-own-1"),
        "the tenant's own target is listed"
    );
    check!(
        !serde_json::to_string(&listed)
            .unwrap_or_default()
            .contains("conformance-not-a-secret"),
        "credentials are write-only"
    );
    ok(
        s.b.put_tenant_quota(&ctx.tenant("main"), &quota(0), None)
            .await,
        "B's tenant",
    )?;
    let b_targets = ok(s.b.targets(&tenant).await, "B's targets")?;
    check!(
        !b_targets.iter().any(|t| t.target_id == "tgt-own-1"),
        "A's own target is not B's"
    );
    let report = ok(
        s.a.verify_target(&tenant, "tgt-own-1", None).await,
        ":verify",
    )?;
    check!(report.ok, "{report:?}");
    ok(
        s.a.target_state(&tenant, "tgt-own-1", TargetVerb::Drain, None)
            .await,
        ":drain",
    )?;
    ok(
        s.a.target_state(&tenant, "tgt-own-1", TargetVerb::Disable, None)
            .await,
        ":disable",
    )?;
    Ok(())
}

async fn registration(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("main");
    let instance = format!("{}-llm-1", ctx.run);
    let registration: InstanceRegistration = serde_json::from_value(json!({
        "tenant_id": tenant, "client_id": "client-1", "group_id": "eng-1", "labels": { "agent": "test-echo" }, "managed": false, "runtime": "claude-code",
        "models": { "code": { "primary": "anthropic/claude-sonnet-5-5", "fallbacks": [] } },
        "budget": { "usd_per_working_hour": "2.50", "warn_ratio": "0.8", "on_exhausted": "pause_task" },
        "cost_centre": "production", "runtime_providers_callable": ["anthropic"]
    }))
    .map_err(|e| fail(e.to_string()))?;
    let result = life(
        s.a.register_instance(&instance, &registration, None).await,
        "PUT /control/v1/instances/{id}",
    )?;
    check!(
        result.token_kv_path == format!("kv-instances/{instance}/llm"),
        "the token is never returned, only where it is: {result:?}"
    );
    let killed = life(
        s.a.kill(
            &KillRequest {
                scope: "instance".into(),
                id: instance.clone(),
                tenant_id: Some(tenant.clone()),
                reason: "conformance".into(),
                issued_by: "suite".into(),
            },
            None,
        )
        .await,
        "POST /control/v1/kill",
    )?;
    refused(
        s.a.kill(
            &KillRequest {
                scope: "global".into(),
                id: "all".into(),
                tenant_id: None,
                reason: "x".into(),
                issued_by: "suite".into(),
            },
            None,
        )
        .await,
        "forbidden",
        "the global kill switch is staff's",
    )?;
    life(s.a.lift_kill(&killed.kill_id, None).await, "DELETE kill")?;
    refused(
        s.b.kill(
            &KillRequest {
                scope: "instance".into(),
                id: instance.clone(),
                tenant_id: Some(tenant.clone()),
                reason: "x".into(),
                issued_by: "suite".into(),
            },
            None,
        )
        .await,
        "not_found",
        "caller B killing A's instance",
    )?;
    refused(
        s.b.register_instance(&instance, &registration, None).await,
        "not_found",
        "caller B registering under A's tenant",
    )?;
    let events = ok(s.a.inference_events(None, 0).await, "inference events")?;
    check!(
        events.events.iter().any(|e| e.kind == "kill.applied")
            && events.events.iter().any(|e| e.kind == "kill.lifted"),
        "kill events"
    );
    life(
        s.a.deregister_instance(&instance, None).await,
        "DELETE instance",
    )?;
    Ok(())
}

async fn inference_capture(s: &Subjects, ctx: &Ctx) -> CaseResult {
    let tenant = ctx.tenant("main");
    let instance = format!("{}-llm-cap", ctx.run);
    let registration: InstanceRegistration = serde_json::from_value(json!({
        "tenant_id": tenant, "client_id": "client-1", "managed": true, "runtime": "codex",
        "models": { "code": { "primary": "anthropic/claude-sonnet-5-5", "fallbacks": [] } },
        "budget": { "usd_per_working_hour": "1", "warn_ratio": "0.8", "on_exhausted": "pause_task" },
        "cost_centre": "eval"
    }))
    .map_err(|e| fail(e.to_string()))?;
    life(
        s.a.register_instance(&instance, &registration, None).await,
        "PUT /control/v1/instances/{id}",
    )?;
    let created = life(
        s.a.capture(
            &instance,
            &CaptureRequest {
                hours: 2,
                approver_subject: "op".into(),
                reason: "debug".into(),
            },
            None,
        )
        .await,
        "capture",
    )?;
    check!(!created.capture_id.is_empty(), "{created:?}");
    refused(
        s.a.capture(
            &instance,
            &CaptureRequest {
                hours: 25,
                approver_subject: "op".into(),
                reason: "debug".into(),
            },
            None,
        )
        .await,
        "invalid_request",
        "a capture longer than 24 h",
    )?;
    Ok(())
}
