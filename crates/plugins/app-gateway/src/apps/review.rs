//! Bind an approval to one release program, the exact route, the gateway and
//! the rights already granted. The caller has verified the signed document.
mod publication;
pub(super) use publication::confirmation;

use std::sync::Arc;

use ever_one_app_gateway_api::apps::{ReleaseReview, ReviewedApp};
use ever_one_app_gateway_api::{
    AppProbe, AppRoute, GatewayApps, GatewayWish, ProbeCall, ProbeResult, Published,
};
use ever_one_approvals_api::{
    ApprovalKind, ApprovalRecords, Consumption, Effect, Question, Rule, Ticket, digest, pinned,
};
use ever_one_core::OneError;
use serde_json::{Value, json};

use super::{
    InForce, Publisher, agreed, db_error, gateway_on, host_taken, lock_gateways, settle, to_json,
};

pub(crate) struct Rights;

impl ApprovalKind for Rights {
    fn id(&self) -> &'static str {
        "app.rights"
    }

    fn review(&self, payload: &Value) -> Result<Rule, OneError> {
        if !["gateway", "app", "host", "target", "rights"]
            .into_iter()
            .all(|key| {
                payload[key]
                    .as_str()
                    .is_some_and(|s| !s.is_empty() && !s.chars().any(char::is_control))
            })
            || !payload["envelope"].as_str().is_some_and(pinned)
            || !payload["route"].as_str().is_some_and(pinned)
            || !payload["wider"]
                .as_array()
                .is_some_and(|v| !v.is_empty() && v.iter().all(Value::is_string))
        {
            return Err(OneError::invalid("invalid App rights proposal"));
        }
        Ok(Rule {
            permission: crate::MANAGE,
            title: format!(
                "Grant additional rights to {}",
                payload["app"].as_str().unwrap_or_default()
            ),
            effect: Effect::Write,
            // A signed document cannot be edited in an approval. A new
            // package asks a new question and supersedes the older one.
            changes: false,
        })
    }
}

fn question(
    route: &AppRoute,
    release: &ReleaseReview,
    gateway: &str,
    before: Option<&InForce>,
    proposal: &Published,
) -> Result<Question, OneError> {
    let Published::Proposed { rights, wider } = proposal else {
        return Err(OneError::invalid("no proposed rights"));
    };
    Ok(Question {
        kind: "app.rights".into(),
        workspace: route.app.workspace,
        environment: release.environment_id.clone(),
        subject: digest(&to_json(&route.app)?)?,
        requester: None,
        program: Some(release.program.clone()),
        bound_to: release.package.clone(),
        payload: json!({
            "envelope":release.envelope,
            "app":route.app.app, "gateway":gateway, "host":route.host, "target":route.target,
            "route":digest(&to_json(route)?)?, "rights":rights, "wider":wider,
            "agreed":before.and_then(|r| r.hash.as_ref()),
            "access":route.access, "signIn":route.sign_in,
        }),
        facts: json!({"environment":route.app.environment, "resource":route.resource}),
        claims: json!({}),
    })
}

#[derive(Clone)]
pub(super) struct Scope {
    route: AppRoute,
    gateway: String,
    release: ReleaseReview,
    ticket: Option<Ticket>,
    records: ApprovalRecords,
}

impl Scope {
    pub(super) fn check(&self, route: &AppRoute, gateway: &str) -> Result<(), OneError> {
        if &self.route != route || self.gateway != gateway {
            return Err(OneError::conflict(
                "App route or gateway changed after review",
            ));
        }
        Ok(())
    }

    pub(super) async fn consume(
        &self,
        approval: Option<&str>,
        before: Option<&InForce>,
        proposed: &Published,
    ) -> Result<bool, OneError> {
        let Some(ticket) = &self.ticket else {
            return Ok(false);
        };
        if approval != Some(ticket.id.as_str()) {
            return Ok(false);
        }
        let q = question(&self.route, &self.release, &self.gateway, before, proposed)?;
        Ok(self.records.get()?.claim(ticket, &q).await? == Consumption::Granted)
    }
}

#[derive(PartialEq, Eq)]
struct Enrollment {
    key: String,
    version: u64,
}

async fn enrollment(
    conn: &mut sqlx::PgConnection,
    wish: &GatewayWish,
) -> Result<Enrollment, OneError> {
    let active: Option<(i64, Value)> = sqlx::query_as(
        "SELECT policy_version, control_key_jwk FROM p_app_gateway.gateways
          WHERE id=$1 AND form='server' AND removed_at IS NULL
            AND workspace_id=$2 AND target_id=$3 AND control_key_jwk IS NOT NULL
            AND confirmed_version=policy_version AND confirmed_version>0
            AND report #>> '{program,digest}'=$4
            AND report #> '{policy,stored}'=to_jsonb(policy_version)
            AND last_seen_at > now() - interval '5 minutes'",
    )
    .bind(&wish.gateway)
    .bind(wish.workspace.to_string())
    .bind(&wish.target)
    .bind(&wish.digest)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    let Some((version, jwk)) = active else {
        return Err(OneError::forbidden(
            "the installed gateway has not recently confirmed this policy and program",
        ));
    };
    let control = ever_one_crypto::es256::Es256PublicKey::from_jwk(&jwk)
        .ok_or_else(|| OneError::forbidden("invalid gateway control key"))?;
    let version =
        u64::try_from(version).map_err(|_| OneError::forbidden("invalid policy version"))?;
    let key = control.thumbprint();
    if !crate::control::probe_allowed(conn, &wish.gateway, &key, &wish.digest, version).await? {
        return Err(OneError::forbidden("gateway enrollment is not ready"));
    }
    Ok(Enrollment { key, version })
}

struct Checked {
    pool: sqlx::PgPool,
    wish: GatewayWish,
    expected: Enrollment,
    approval: Option<(ApprovalRecords, Ticket, Question)>,
    provider: Arc<dyn AppProbe>,
}

impl Checked {
    async fn current(&self) -> Result<(), OneError> {
        let seen = {
            let mut conn = self.pool.acquire().await.map_err(|e| db_error(&e))?;
            enrollment(&mut conn, &self.wish).await?
        };
        if self.expected != seen {
            return Err(OneError::forbidden("the reviewed gateway policy changed"));
        }
        if let Some((records, ticket, q)) = &self.approval
            && !records.get()?.approved(ticket, q).await?
        {
            return Err(OneError::forbidden(
                "the reviewed permissions are no longer approved",
            ));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl AppProbe for Checked {
    async fn call(&self, probe: &ProbeCall) -> Result<ProbeResult, OneError> {
        // A provider can outlive a decision. A check already in flight
        // when permission changes must never count for promotion.
        self.current().await?;
        let outcome = self.provider.call(probe).await?;
        self.current().await?;
        Ok(outcome)
    }
}

/// Supply only the staged route and signed envelope from the review, never a
/// destination from a health request. A decision is spent only on publication.
pub(super) async fn probes(
    publisher: &Publisher,
    wish: &GatewayWish,
) -> Result<ever_one_app_gateway_api::AppProbes, OneError> {
    let scope = publisher
        .scope
        .as_ref()
        .ok_or_else(|| OneError::forbidden("review the release before probing"))?;
    let route = &scope.route;
    scope.check(route, &wish.gateway)?;
    if route.app.workspace != wish.workspace || route.target != wish.target {
        return Err(OneError::forbidden(
            "gateway placement differs from the review",
        ));
    }
    let mut conn = publisher.pool.acquire().await.map_err(|e| db_error(&e))?;
    let expected = enrollment(&mut conn, wish).await?;
    let before = agreed(&mut conn, &scope.gateway, &route.app).await?;
    let approval = if let (_, Some((_, proposal))) = settle(route, before.clone(), None)? {
        let ticket = scope
            .ticket
            .as_ref()
            .ok_or_else(|| OneError::forbidden("review new rights before probing"))?;
        let q = question(
            route,
            &scope.release,
            &scope.gateway,
            before.as_ref(),
            &proposal,
        )?;
        if !scope.records.get()?.approved(ticket, &q).await? {
            return Err(OneError::forbidden("approve the release before probing"));
        }
        Some((scope.records.clone(), ticket.clone(), q))
    } else {
        None
    };
    let owner = crate::owner::of(&mut conn).await?;
    let backend = crate::keys::backend(&publisher.backends)?;
    let ready = publisher
        .keys
        .ready(&mut conn, backend.as_ref(), route.app.workspace)
        .await?
        .ok_or_else(|| OneError::forbidden("missing policy key"))?;
    let stage = ever_one_app_gateway_link::probe::ApprovedStage {
        wish,
        owner: &owner,
        version: &scope.release.envelope,
        route,
    };
    let provider =
        publisher
            .probes
            .bind_at(stage, ready.signer, expected.key.clone(), expected.version)?;
    let slot = ever_one_app_gateway_api::AppProbes::new();
    slot.install(Arc::new(Checked {
        pool: publisher.pool.clone(),
        wish: wish.clone(),
        expected,
        approval,
        provider,
    }))?;
    Ok(slot)
}

pub(super) async fn bind(
    publisher: &Publisher,
    route: &AppRoute,
    release: ReleaseReview,
) -> Result<ReviewedApp, OneError> {
    if publisher.scope.is_some()
        || !pinned(&release.package)
        || !pinned(&release.envelope)
        || !release.environment_id.starts_with("env_")
        || ever_one_programs::ProgramId::parse(&release.program).is_err()
    {
        return Err(OneError::invalid(
            "expected a signed release, owning environment and program",
        ));
    }
    let mut tx = publisher.pool.begin().await.map_err(|e| db_error(&e))?;
    let gateway = gateway_on(&mut tx, route.app.workspace, &route.target).await?;
    lock_gateways(&mut tx, &route.app, Some(&gateway)).await?;
    if let Some(reason) = host_taken(&mut tx, &gateway, route).await? {
        return Err(OneError::conflict(reason));
    }
    let before = agreed(&mut tx, &gateway, &route.app).await?;
    let (_, waiting) = settle(route, before.clone(), None)?;
    let ticket = if let Some((_, proposal)) = waiting {
        let q = question(route, &release, &gateway, before.as_ref(), &proposal)?;
        Some(publisher.records.get()?.open(&q).await?)
    } else {
        None
    };
    tx.commit().await.map_err(|e| db_error(&e))?;
    let request = ticket.as_ref().map(|t| t.id.clone());
    let mut bound = publisher.clone();
    bound.scope = Some(Scope {
        route: route.clone(),
        gateway,
        release,
        ticket,
        records: publisher.records.clone(),
    });
    let publishers = GatewayApps::new();
    publishers.install(Arc::new(bound))?;
    Ok(ReviewedApp {
        publishers,
        request,
    })
}
