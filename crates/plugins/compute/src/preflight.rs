//! The pre-flight check `compute` owns (spec 083 / H62 plan §3): `target.ready`. The target the
//! deploy runs on exists for the person, answers, and can carry the kind; without a chosen target,
//! the workspace has somewhere to run it at all. Read as the person who asks: without
//! `compute:read` the check says nothing (no target's name or health reaches them).

use async_trait::async_trait;
use ever_one_core::{Authorizer as _, OneError};
use ever_one_plugin_api::ActionContext;
use ever_one_preflight_api::{Finding, Next, PreflightCheck, PreflightInput};
use serde_json::Value;

use crate::{Deps, targets};

/// `target.ready`.
pub(crate) struct TargetReady(pub(crate) Deps);

#[async_trait]
impl PreflightCheck for TargetReady {
    fn id(&self) -> &'static str {
        "target.ready"
    }

    fn applies(&self, input: &PreflightInput) -> bool {
        input.kind.is_some()
    }

    async fn check(&self, input: &PreflightInput) -> Result<Vec<Finding>, OneError> {
        if self
            .0
            .tenancy
            .authorize(&input.principal, input.workspace, "compute:read")
            .await
            .is_err()
        {
            return Ok(Vec::new());
        }
        let id = self.id();
        let cx = ActionContext {
            principal: input.principal.clone(),
            workspace: input.workspace,
        };
        let Some(target) = &input.target else {
            let listed = targets::list(&self.0, &cx, None).await?;
            return Ok(if listed.as_array().is_none_or(Vec::is_empty) {
                vec![
                    Finding::blocker(
                        id,
                        "target.missing",
                        "workspace",
                        "No place to run this yet: attach a server or connect a cluster.",
                    )
                    .with_next(Next::PickTarget),
                ]
            } else {
                Vec::new()
            });
        };
        let view = match targets::get(&self.0, &cx, target).await {
            Ok(v) => v,
            Err(OneError::NotFound(_)) => {
                return Ok(vec![
                    Finding::blocker(
                        id,
                        "target.missing",
                        target,
                        "No such target in this workspace: pick another.",
                    )
                    .with_next(Next::PickTarget),
                ]);
            }
            Err(e) => return Err(e),
        };
        let mut out = Vec::new();
        if view["health"] == "unreachable" {
            out.push(
                Finding::blocker(
                    id,
                    "target.unhealthy",
                    target,
                    "The target does not answer: wait for it, or pick another.",
                )
                .with_next(Next::PickTarget),
            );
        }
        let caps = &view["capabilities"];
        let routed = matches!(input.kind.as_deref(), Some("app" | "stack" | "static"));
        if routed && caps["public_ingress"] == Value::Bool(false) {
            out.push(Finding::warning(
                id,
                "target.no_public_ingress",
                target,
                "The target has no public address: the app is reached inside its network only.",
            ));
        }
        let builds = matches!(
            input.builder.as_deref(),
            Some("detect" | "dockerfile" | "static")
        );
        if builds && caps.get("build").is_none_or(Value::is_null) {
            // A warning until builds exist (spec H11): they may run on the workspace's build
            // capacity instead of the target.
            out.push(
                Finding::warning(
                    id,
                    "target.no_builder",
                    target,
                    "The target cannot build: builds run on the workspace's build capacity, when it has any.",
                )
                .with_next(Next::PickTarget),
            );
        }
        Ok(out)
    }
}
