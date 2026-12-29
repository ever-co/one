//! The only outbound requests the provider can make.

use ever_one_edge_cloud_api::{Call, Operation, Phase, ProviderError as Error};
use reqwest::{RequestBuilder, Response, multipart::Form};
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;

use super::Cloudflare;

pub(super) struct Api<'a> {
    pub(super) provider: &'a Cloudflare,
    pub(super) call: &'a Call<'a>,
    pub(super) root: String,
    pub(super) script: String,
    token: &'a str,
}

fn name(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

pub(super) fn valid_version(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

#[derive(Deserialize)]
struct Envelope {
    success: bool,
    errors: Option<Vec<Value>>,
    result: Value,
    result_info: Option<Value>,
}

impl<'a> Api<'a> {
    pub(super) fn new(provider: &'a Cloudflare, call: &'a Call<'a>) -> Result<Self, Error> {
        let p = call.plan();
        if !name(&p.script)
            || !name(&p.gateway)
            || p.account.len() != 32
            || !p.account.bytes().all(|c| c.is_ascii_hexdigit())
            || ![&p.version, &p.gateway_version, &p.deployment]
                .iter()
                .all(|id| valid_version(id))
        {
            return Err(Error::Refused("invalid cloud identity"));
        }
        let token = call
            .credential()
            .get("token")
            .ok_or(Error::Unauthorized)?
            .expose();
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Error::Unauthorized);
        }
        let root = format!("{}/accounts/{}/workers", provider.base, p.account);
        let script = format!("{root}/scripts/{}", p.script);
        Ok(Self {
            provider,
            call,
            root,
            script,
            token,
        })
    }

    async fn get(&self, path: String) -> Result<Value, Error> {
        let request = self.provider.http.get(path);
        self.send(Operation::Read, request, None)
            .await
            .map(|(_, v)| v)
    }

    pub(super) async fn post_version(&self, form: Form) -> Result<Value, Error> {
        let request = self
            .provider
            .http
            .post(format!("{}/versions", self.script))
            .multipart(form);
        self.send(Operation::Version, request, None)
            .await
            .map(|(_, v)| v)
    }

    pub(super) async fn send(
        &self,
        op: Operation,
        request: RequestBuilder,
        jwt: Option<&str>,
    ) -> Result<(u16, Value), Error> {
        self.call.check(Phase::Before(op)).await?;
        let result = match request.bearer_auth(jwt.unwrap_or(self.token)).send().await {
            Ok(response) => Self::decode(response, "workers").await,
            Err(_) => Err(Error::Unavailable),
        };
        if let Err(Error::RateLimited(until)) = &result {
            self.call.block(*until).await?;
        }
        if op != Operation::Read {
            self.call.check(Phase::After(op)).await?;
        }
        result
    }

    pub(super) async fn decode(
        response: Response,
        permission: &'static str,
    ) -> Result<(u16, Value), Error> {
        let status = response.status().as_u16();
        match status {
            200..=299 => (),
            401 => return Err(Error::Unauthorized),
            402 => return Err(Error::PlanNeeded),
            403 => return Err(Error::MissingRight(permission)),
            404 => return Err(Error::NotFound),
            409 | 412 => return Err(Error::Conflict("provider state changed")),
            413 => return Err(Error::Quota("upload size")),
            429 => {
                let seconds = response
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<i64>().ok())
                    .filter(|s| *s > 0)
                    .unwrap_or(300);
                let until = OffsetDateTime::now_utc()
                    .unix_timestamp()
                    .saturating_add(seconds);
                return Err(Error::RateLimited(until));
            }
            408 | 500..=599 => return Err(Error::Unavailable),
            _ => return Err(Error::Refused("provider rejected request")),
        }
        let envelope = ever_one_outbound::json_capped::<Envelope>(
            response,
            ever_one_outbound::DEFAULT_BODY_CAP,
        )
        .await
        .map_err(|_| Error::Unavailable)?;
        if !envelope.success
            || envelope.errors.is_some_and(|e| !e.is_empty())
            || envelope.result.is_null()
        {
            return Err(Error::Refused("provider rejected operation"));
        }
        if envelope.result.as_array().is_some_and(Vec::is_empty)
            && envelope
                .result_info
                .is_some_and(|info| info["total_count"].as_u64() != Some(0))
        {
            return Err(Error::Conflict("incomplete domain list"));
        }
        Ok((status, envelope.result))
    }

    // Only the first deployment is active. Decline split traffic and earlier
    // pending candidates. No implicit creation if this is the first install.
    async fn deployment(
        &self,
        script: &str,
        version: &str,
        expected: Option<&str>,
    ) -> Result<(), Error> {
        let result = self.get(format!("{script}/deployments")).await?;
        let deployment = &result["deployments"][0];
        let versions = &deployment["versions"];
        if expected.is_some_and(|id| deployment["id"] != id)
            || deployment["strategy"] != "percentage"
            || versions.as_array().is_none_or(|v| v.len() != 1)
            || versions[0]["version_id"] != version
            || versions[0]["percentage"].as_f64() != Some(100.0)
        {
            return Err(Error::Conflict("deployment changed or split"));
        }
        Ok(())
    }

    pub(super) async fn baseline(&self) -> Result<(), Error> {
        let p = self.call.plan();
        let public = self.get(format!("{}/subdomain", self.script)).await?;
        if public["enabled"] != false || public["previews_enabled"] != false {
            return Err(Error::Conflict("public or preview endpoint"));
        }
        let domains = self
            .get(format!("{}/domains?service={}", self.root, p.script))
            .await?;
        if !domains.as_array().is_some_and(Vec::is_empty) {
            return Err(Error::Conflict("custom domain on private app"));
        }
        self.deployment(&self.script, &p.version, Some(&p.deployment))
            .await?;
        // Never drop existing settings, secrets or services when replacing an
        // app. This first adapter understands only a private asset binding.
        self.verify_version(&p.version, None).await?;

        let gateway = format!("{}/scripts/{}", self.root, p.gateway);
        self.deployment(&gateway, &p.gateway_version, None).await?;
        let version = self
            .get(format!("{gateway}/versions/{}", p.gateway_version))
            .await?;
        let Some(bindings) = version["resources"]["bindings"].as_array() else {
            return Err(Error::Conflict("gateway unavailable"));
        };
        let mut named = bindings.iter().filter(|b| b["name"] == p.binding);
        if version["id"] != p.gateway_version
            || !named.next().is_some_and(|b| {
                b["type"] == "service"
                    && b["service"] == p.script
                    && b["entrypoint"].is_null()
                    && (b["environment"].is_null() || b["environment"] == "production")
            })
            || named.next().is_some()
        {
            return Err(Error::Conflict("private gateway binding changed"));
        }
        Ok(())
    }

    pub(super) async fn verify_version(
        &self,
        version: &str,
        assets: Option<bool>,
    ) -> Result<(), Error> {
        let candidate = self
            .get(format!("{}/versions/{version}", self.script))
            .await?;
        let bindings = candidate["resources"]["bindings"]
            .as_array()
            .ok_or(Error::Conflict("version bindings unavailable"))?;
        if candidate["id"] != version
            || assets.is_some_and(|expected| bindings.len() != usize::from(expected))
            || bindings.len() > 1
            || bindings
                .iter()
                .any(|b| b["type"] != "assets" || b["name"] != "ASSETS")
        {
            return Err(Error::Conflict("unexpected version or binding"));
        }
        Ok(())
    }
}
