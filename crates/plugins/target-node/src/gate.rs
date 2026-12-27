//! The `platform` gate's node asks (spec 027 / H06 decision 4a). A node's edge asks
//! whether a request at a gated route passes (`edge.gate`), and trades the one-time code a
//! browser brought back from signing in for the host's token (`edge.gate_session`). One answers
//! only for a route in a scope it sent that server, reading the route's gate from what it sent,
//! never from what the node says.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_deploy_api::workload_target::{TargetDirectory, TargetKind};
use ever_one_edge_api::{
    Auth, EdgeGates, EdgeNames, GateCheck, GateOidc, GateRoutes, GateVerdict, GatedRoute,
};
use ever_one_node_proto::command::{ErrorCode, Outcome};
use ever_one_node_proto::runtime::{GateAnswer, GateAsk, GateSessionAnswer, GateSessionAsk};
use serde_json::Value;

use crate::scopes::Scopes;

/// Registers the gate's asks where the node asks, the names and the store are.
///
/// # Errors
/// The gated routes' slot refuses, through a copy not bound to this plugin.
pub(crate) fn register(
    r: &ever_one_plugin_api::Resources,
    directory: &TargetDirectory,
) -> Result<(), ever_one_core::OneError> {
    if let (Some(asks), Some(names), Some(pool)) = (
        r.get::<ever_one_node_proto::NodeAsks>(),
        r.get::<EdgeNames>(),
        r.get::<sqlx::PgPool>(),
    ) {
        let gate = Arc::new(Gate {
            directory: directory.clone(),
            scopes: Scopes::new(pool),
            names,
        });
        asks.add(ever_one_node_proto::runtime::EDGE_GATE, gate.clone());
        asks.add(
            ever_one_node_proto::runtime::EDGE_GATE_SESSION,
            Arc::new(Session(gate)),
        );
    }
    // The gated routes by host, for a gate's sign-in start.
    if let (Some(slot), Some(pool)) = (r.get::<EdgeGates>(), r.get::<sqlx::PgPool>()) {
        slot.install(Arc::new(Gates(Scopes::new(pool))))?;
    }
    Ok(())
}

/// The gated routes this target sent, by host: a narrow read of the stored scopes.
pub(crate) struct Gates(pub(crate) Scopes);

#[async_trait]
impl GateRoutes for Gates {
    async fn gated(&self, host: &str) -> Result<Option<GatedRoute>, ever_one_core::OneError> {
        let host = host.trim().to_ascii_lowercase();
        for (_, sent) in self.0.gating_scopes(&host).await? {
            if let Some(r) = sent
                .state
                .http_routes
                .iter()
                .find(|r| r.auth.is_gate() && r.hosts.contains(&host))
            {
                return Ok(Some(GatedRoute {
                    workspace: sent.subject.workspace,
                    environment: sent.subject.environment.clone(),
                    resource: sent.subject.resource.clone(),
                    route: r.id.clone(),
                    auth: r.auth.clone(),
                }));
            }
        }
        Ok(None)
    }
}

/// `edge.gate`: whether a request at a gated route passes.
pub(crate) struct Gate {
    /// The targets (a node target's server).
    pub(crate) directory: TargetDirectory,
    /// What was sent of each workload's edge scope.
    pub(crate) scopes: Scopes,
    /// The verdict and the sessions (`domains`).
    pub(crate) names: EdgeNames,
}

/// `edge.gate_session`: a host's token for a one-time code.
pub(crate) struct Session(pub(crate) Arc<Gate>);

type Refusal = (&'static str, String);

fn failed(e: &ever_one_core::OneError) -> Refusal {
    (ErrorCode::FAILED, e.to_string())
}

impl Gate {
    /// Whether `target` is `server`'s node target.
    async fn on(&self, server: &str, target: &str) -> Result<bool, Refusal> {
        let Some(row) = self
            .directory
            .resolve(target)
            .await
            .map_err(|e| failed(&e))?
        else {
            return Ok(false);
        };
        Ok(row.kind == TargetKind::Node
            && row.config.get("server_id").and_then(Value::as_str) == Some(server))
    }

    async fn verdict(&self, server: &str, ask: &GateAsk) -> Result<GateAnswer, Refusal> {
        let host = ask.host.trim().to_ascii_lowercase();
        // A node route's id is its workload route's (`<scope>/<route>`), with a `~` suffix
        // when it is one of several serving the route's hosts (decisions 9, 11).
        let base = ask.route.split('~').next().unwrap_or_default();
        let Some((scope, _)) = base.rsplit_once('/') else {
            return Err((
                ErrorCode::INVALID,
                format!("`{}` is not a route id", ask.route),
            ));
        };
        for (target, sent) in self
            .scopes
            .with_scope(scope)
            .await
            .map_err(|e| failed(&e))?
        {
            if !self.on(server, &target).await? {
                continue;
            }
            let gated = sent
                .state
                .http_routes
                .iter()
                .filter(|r| r.id == ask.route && r.hosts.contains(&host))
                .find_map(|r| match &r.auth {
                    Auth::Platform { roles } => Some((roles.clone(), None)),
                    Auth::Oidc {
                        issuer,
                        allowed_emails,
                        allowed_groups,
                        ..
                    } => Some((
                        Vec::new(),
                        Some(GateOidc {
                            issuer: issuer.clone(),
                            allowed_emails: allowed_emails.clone(),
                            allowed_groups: allowed_groups.clone(),
                        }),
                    )),
                    _ => None,
                });
            let Some((roles, oidc)) = gated else {
                continue;
            };
            let verdict = self
                .names
                .gate(&GateCheck {
                    workspace: sent.subject.workspace,
                    host: host.clone(),
                    uri: ask.uri.clone(),
                    roles,
                    oidc,
                    token: ask.token.clone(),
                })
                .await
                .map_err(|e| failed(&e))?;
            return Ok(match verdict {
                GateVerdict::Allow { account } => GateAnswer {
                    allow: true,
                    account: Some(account),
                    location: None,
                    reason: None,
                },
                GateVerdict::SignIn { location } => GateAnswer {
                    allow: false,
                    account: None,
                    location: Some(location),
                    reason: None,
                },
                GateVerdict::Deny { reason } => GateAnswer {
                    allow: false,
                    account: None,
                    location: None,
                    reason: Some(reason),
                },
            });
        }
        Err((
            ErrorCode::NOT_FOUND,
            format!(
                "no gated route `{}` of this server answers {host}",
                ask.route
            ),
        ))
    }

    async fn session(
        &self,
        server: &str,
        ask: &GateSessionAsk,
    ) -> Result<GateSessionAnswer, Refusal> {
        let host = ask.host.trim().to_ascii_lowercase();
        let mut found = false;
        for target in self.scopes.gating(&host).await.map_err(|e| failed(&e))? {
            if self.on(server, &target).await? {
                found = true;
                break;
            }
        }
        if !found {
            return Err((
                ErrorCode::FORBIDDEN,
                format!("this server serves no gated route at {host}"),
            ));
        }
        let session = self
            .names
            .gate_session(&host, &ask.code)
            .await
            .map_err(|e| failed(&e))?
            .ok_or_else(|| {
                (
                    ErrorCode::NOT_FOUND,
                    "the sign-in code is unknown, used or past its minute: sign in again"
                        .to_owned(),
                )
            })?;
        Ok(GateSessionAnswer {
            token: session.token,
            max_age_s: session.max_age_s,
        })
    }
}

#[async_trait]
impl ever_one_node_proto::AskHandler for Gate {
    async fn answer(&self, server: &str, payload: &Value) -> Outcome {
        let Ok(ask) = serde_json::from_value::<GateAsk>(payload.clone()) else {
            return Outcome::error(
                ErrorCode::INVALID,
                "an `edge.gate` names a route, a host and a path",
            );
        };
        match self.verdict(server, &ask).await {
            Ok(answer) => Outcome::Ok {
                value: serde_json::to_value(answer).unwrap_or(Value::Null),
            },
            Err((code, message)) => Outcome::error(code, message),
        }
    }
}

#[async_trait]
impl ever_one_node_proto::AskHandler for Session {
    async fn answer(&self, server: &str, payload: &Value) -> Outcome {
        let Ok(ask) = serde_json::from_value::<GateSessionAsk>(payload.clone()) else {
            return Outcome::error(
                ErrorCode::INVALID,
                "an `edge.gate_session` names a host and a code",
            );
        };
        match self.0.session(server, &ask).await {
            Ok(answer) => Outcome::Ok {
                value: serde_json::to_value(answer).unwrap_or(Value::Null),
            },
            Err((code, message)) => Outcome::error(code, message),
        }
    }
}
