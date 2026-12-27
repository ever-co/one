//! What a node asks One for its pulls (spec 026 decision 19): a short-lived credential
//! for an image's registry, minted when the node asks (an `ask` on its own link, spec 025) and
//! never kept. Only a node that runs the resource gets one, only for that resource's
//! workspace, only to pull, and for ten minutes at most.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_deploy_api::workload_target::TargetDirectory;
use ever_one_image_registry_api::RegistryReaders;
use ever_one_image_registry_api::reference::Reference;
use ever_one_node_proto::command::{ErrorCode, Outcome};
use ever_one_node_proto::runtime::{PullAsk, PullCredential};
use ever_one_resources_api::slots::ResourceSpecs;
use serde_json::Value;

/// How long a pull credential lives.
pub(crate) const PULL_TTL: Duration = Duration::from_secs(600);

/// The `registry.pull` answer.
pub(crate) struct PullGrants {
    /// The resources (their workspace and placement).
    pub(crate) specs: ResourceSpecs,
    /// The targets (a node target's server).
    pub(crate) directory: TargetDirectory,
    /// The workspaces' registries.
    pub(crate) registries: RegistryReaders,
}

#[async_trait]
impl ever_one_node_proto::AskHandler for PullGrants {
    async fn answer(&self, server: &str, payload: &Value) -> Outcome {
        let Ok(ask) = serde_json::from_value::<PullAsk>(payload.clone()) else {
            return Outcome::error(
                ErrorCode::INVALID,
                "a `registry.pull` names a workspace, a resource and an image",
            );
        };
        match self.grant(server, &ask).await {
            Ok(credential) => Outcome::Ok {
                value: serde_json::to_value(credential).unwrap_or(Value::Null),
            },
            Err((code, message)) => Outcome::error(code, message),
        }
    }
}

impl PullGrants {
    async fn grant(
        &self,
        server: &str,
        ask: &PullAsk,
    ) -> Result<Option<PullCredential>, (&'static str, String)> {
        let failed = |e: ever_one_core::OneError| (ErrorCode::FAILED, e.to_string());
        // A per-ref instance (`res_x@ref`) pulls as its resource.
        let resource = ask.resource.split('@').next().unwrap_or_default();
        let snapshot = crate::status::placed_on(&self.specs, &self.directory, server, resource)
            .await
            .map_err(failed)?
            .filter(|s| s.workspace.to_string() == ask.workspace)
            .ok_or_else(|| {
                (
                    ErrorCode::FORBIDDEN,
                    format!("`{resource}` does not run on this server"),
                )
            })?;
        let reference: Reference = ask
            .image
            .parse()
            .map_err(|e| (ErrorCode::INVALID, format!("`{}`: {e:?}", ask.image)))?;
        let Some(registry) = self
            .registries
            .open_by_host(snapshot.workspace, reference.registry())
            .await
            .map_err(failed)?
        else {
            return Ok(None);
        };
        let grant = registry
            .pull_grant(reference.repository(), PULL_TTL)
            .await
            .map_err(|e| {
                (
                    ErrorCode::FAILED,
                    format!("the registry granted no pull: {e}"),
                )
            })?;
        Ok(Some(PullCredential {
            registry: grant.registry.clone(),
            username: grant.username.clone(),
            secret: grant.secret.expose().to_owned(),
            expires_at_ms: u64::try_from(grant.expires_at.unix_timestamp_nanos() / 1_000_000)
                .unwrap_or(0),
        }))
    }
}
