//! Independently check the two provider-owned names after the runtime
//! observation. All requests to the public Internet use a separate client.
//! A timeout, DNS error, redirect or authenticated challenge proves nothing.
use super::{Cloudflare, client::Api, invocation::valid_label};
use ever_one_edge_cloud_api::{InvocationRequest, ProviderError as Error};
use ever_one_outbound::public;
use serde_json::Value;
use std::time::Duration;

pub(super) async fn metadata(
    provider: &Cloudflare,
    url: String,
    token: &str,
) -> Result<Value, Error> {
    let response = provider
        .http
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|_| Error::Unavailable)?;
    Api::decode(response, "workers").await.map(|(_, v)| v)
}

pub(super) async fn verify(
    provider: &Cloudflare,
    req: &InvocationRequest<'_>,
    token: &str,
    version: &str,
) -> Result<(), Error> {
    // The caller validated the account, script, version and check path.
    let script = req.script();
    let root = format!("{}/accounts/{}/workers", provider.base, req.account());
    let account = metadata(provider, format!("{root}/subdomain"), token).await?;
    let domain = account["subdomain"]
        .as_str()
        .filter(|s| valid_label(s))
        .ok_or(Error::Conflict("missing account subdomain"))?;
    let script_domain = metadata(
        provider,
        format!("{root}/scripts/{script}/subdomain"),
        token,
    )
    .await?;
    let address = format!("{script}.{domain}.workers.dev");
    let prefix = version
        .get(..8)
        .ok_or(Error::Conflict("missing version prefix"))?;
    if !valid_label(&format!("{prefix}-{script}"))
        || script_domain["enabled"] != false
        || script_domain["previews_enabled"] != false
        || (!script_domain["preview_url_suffix"].is_null()
            && script_domain["preview_url_suffix"] != format!("-{address}"))
    {
        return Err(Error::Conflict("public or unexpected worker address"));
    }
    let internet = public::builder(false, Duration::from_secs(5))
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| Error::Unavailable)?;
    for host in [&address, &format!("{prefix}-{address}")] {
        let path = req.invocation().path.as_str();
        for path in std::iter::once("/").chain((path != "/").then_some(path)) {
            let url = public::check_url(&format!("https://{host}{path}"), false, false)
                .map_err(|_| Error::Refused("invalid public check URL"))?;
            #[cfg(test)]
            let url = {
                assert!(provider.base.starts_with("http://127.0.0.1:"));
                format!("{}/outside/{host}{}", provider.base, url.path())
                    .parse()
                    .map_err(|_| Error::Unavailable)?
            };
            check(&internet, url).await?;
        }
    }
    Ok(())
}

async fn check(client: &reqwest::Client, url: reqwest::Url) -> Result<(), Error> {
    let response = client
        .get(url)
        .header("Cache-Control", "no-cache, no-store")
        .send()
        .await
        .map_err(|_| Error::Unavailable)?;
    if !matches!(response.status().as_u16(), 404 | 410) {
        return Err(Error::Conflict("worker address did not refuse access"));
    }
    Ok(())
}
