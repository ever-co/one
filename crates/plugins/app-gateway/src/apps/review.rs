//! Bind an approval to one release program, the exact route, the gateway and
//! the rights already granted. The caller has verified the signed document.
use std::sync::Arc;

use ever_one_app_gateway_api::apps::{ReleaseReview, ReviewedApp};
use ever_one_app_gateway_api::{AppRoute, GatewayApps, Published};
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

pub(super) async fn bind(
    publisher: &Publisher,
    route: &AppRoute,
    release: ReleaseReview,
) -> Result<ReviewedApp, OneError> {
    if publisher.scope.is_some()
        || !pinned(&release.package)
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
