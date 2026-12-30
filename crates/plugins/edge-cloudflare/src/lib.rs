//! Private app version uploads over the Cloudflare HTTP API (spec 087).
//!
//! Traffic changes require a separate plan, confirmed ownership and private
//! gateway probes. No signup, public endpoint or settings mutation.

mod addresses;
mod assets;
mod bundle;
mod client;
mod d1;
mod deploy;
mod invocation;

#[cfg(test)]
mod tests;

use async_trait::async_trait;
use ever_one_edge_cloud_api::{
    Call, Deployment, EdgeCloudProvider, Package, ProviderError as Error, TIMEOUT, Uploaded,
};
use ever_one_plugin_api::{Capability, PluginId, PluginManifest};
use reqwest::multipart::Part;
use serde_json::Value;

use bundle::Bundle;
use client::Api;

/// Hosts and privileges for the provider. No ambient credentials.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("edge-cloudflare"),
    name: "Cloudflare",
    version: "0.1.0",
    description: "Uploads and deploys versions of existing private apps.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["api.cloudflare.com", "*.workers.dev"],
    env: &[],
    storage: &[],
};

/// Stateless provider. Configuration and credentials live in connected accounts.
pub struct Cloudflare {
    http: reqwest::Client,
    base: String,
}

impl Cloudflare {
    /// Build without making a network request. The endpoint is fixed.
    ///
    /// # Errors
    /// Fails if the outbound HTTP client cannot be constructed.
    pub fn new() -> Result<Self, Error> {
        Self::client("https://api.cloudflare.com/client/v4")
    }

    fn client(base: &str) -> Result<Self, Error> {
        let http = ever_one_outbound::builder(&MANIFEST, [base])
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(TIMEOUT)
            .build()
            .map_err(|_| Error::Unavailable)?;
        Ok(Self {
            http,
            base: base.into(),
        })
    }
}

#[async_trait]
impl EdgeCloudProvider for Cloudflare {
    fn id(&self) -> &'static str {
        "cloudflare"
    }

    async fn query_ledger(
        &self,
        request: &ever_one_edge_cloud_api::LedgerRequest<'_>,
    ) -> Result<Option<ever_one_edge_cloud_api::Reading>, Error> {
        d1::query(self, request).await
    }

    async fn invocation_version(
        &self,
        request: &ever_one_edge_cloud_api::InvocationRequest<'_>,
    ) -> Result<Option<String>, Error> {
        invocation::query(self, request).await
    }

    async fn preflight(&self, call: &Call<'_>, package: Package<'_>) -> Result<(), Error> {
        Bundle::read(call.plan(), package)?;
        Api::new(self, call)?.baseline().await
    }

    async fn observe_traffic(
        &self,
        call: &Call<'_>,
        operation: ever_one_edge_cloud_api::Operation,
        version: &str,
    ) -> Result<Deployment, Error> {
        Api::new(self, call)?
            .observe_traffic(operation, version)
            .await
    }

    async fn stage(&self, call: &Call<'_>, version: &str) -> Result<Deployment, Error> {
        Api::new(self, call)?.stage(version).await
    }

    async fn activate(&self, call: &Call<'_>, stage: &Deployment) -> Result<Deployment, Error> {
        Api::new(self, call)?.activate(stage).await
    }

    async fn code_upload(&self, call: &Call<'_>, package: Package<'_>) -> Result<Uploaded, Error> {
        let mut bundle = Bundle::read(call.plan(), package)?;
        let api = Api::new(self, call)?;
        api.baseline().await?;
        if !bundle.assets.is_empty() {
            let completion = api.assets(&bundle.assets).await?;
            bundle.metadata["assets"]["jwt"] = Value::String(completion);
            // Uploading assets may have taken minutes. Check the baseline again.
            api.baseline().await?;
        }
        // This is an annotation for reconciliation. The reservation in the
        // ledger prevents a second version if the HTTP reply is lost.
        bundle.metadata["annotations"]["workers/message"] = Value::String(call.key().to_owned());
        let meta = Part::text(bundle.metadata.to_string())
            .mime_str("application/json")
            .map_err(|_| Error::Unavailable)?;
        let form = bundle.form.part("metadata", meta);
        let response = api.post_version(form).await?;
        let version = response["id"]
            .as_str()
            .filter(|v| client::valid_version(v) && **v != call.plan().version)
            .ok_or(Error::Conflict("invalid new version"))?;
        api.verify_version(version, Some(bundle.asset_binding))
            .await?;
        api.baseline().await?;
        Ok(Uploaded {
            version: version.into(),
        })
    }
}
