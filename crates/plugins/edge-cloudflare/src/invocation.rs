//! Look up a single provider invocation, never an App log message. Do not
//! expose raw telemetry, request headers, or the response body to any caller.
use super::{
    Cloudflare,
    client::{Api, valid_version},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ever_one_edge_cloud_api::{InvocationRequest, ProviderError as Error};
use serde_json::{Value, json};
use time::OffsetDateTime;

const WINDOW: i64 = 60_000;

pub(super) fn valid_label(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn request_body(req: &InvocationRequest<'_>, now: i64) -> Result<Value, Error> {
    let check = req.invocation();
    if req.account().len() != 32
        || !req.account().bytes().all(|c| c.is_ascii_hexdigit())
        || !valid_label(req.script())
        || !valid_label(&req.plan().gateway)
        || !valid_version(&req.plan().gateway_version)
        || !valid_version(&req.plan().version)
        || !valid_version(&check.deployment)
        || check.deployment == req.plan().deployment
        || check.id.len() != 22
        || !URL_SAFE_NO_PAD
            .decode(&check.id)
            .is_ok_and(|v| v.len() == 16)
        || !(0..120).contains(&now.saturating_sub(check.issued_at))
        || check.host.len() > 253
        || !check.host.contains('.')
        || !check.host.split('.').all(valid_label)
        || !check.path.starts_with('/')
        || check.path.len() > 1024
        || check.path.contains("//")
        || check.path.split('/').any(|p| matches!(p, "." | ".."))
        || !check
            .path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'~' | b'_'))
    {
        return Err(Error::Refused("invalid binding check"));
    }
    let start = check.issued_at.saturating_mul(1000);
    let end = start
        .saturating_add(WINDOW)
        .min(now.saturating_add(1).saturating_mul(1000));
    let filter =
        |key: &str, value: &str| json!({"key":key,"type":"string","operation":"=","value":value});
    Ok(json!({
        "queryId":format!("probe-{}",check.id), "dry":true, "view":"events", "limit":2,
        "timeframe":{"from":start,"to":end},
        "parameters":{"filterCombination":"and","filters":[
            filter("$metadata.type","cf-worker-event"),
            filter("$workers.scriptName",req.script()),
            filter("$workers.event.request.headers.x-ever-probe-id",&check.id)
        ]}
    }))
}

pub(super) async fn query(
    provider: &Cloudflare,
    req: &InvocationRequest<'_>,
) -> Result<Option<String>, Error> {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let body = request_body(req, now)?;
    let token = req
        .credential()
        .get("token")
        .ok_or(Error::Unauthorized)?
        .expose();
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(Error::Unauthorized);
    }
    let endpoint = format!(
        "{}/accounts/{}/workers/observability/telemetry/query",
        provider.base,
        req.account()
    );
    let response = provider
        .http
        .post(endpoint)
        .bearer_auth(token)
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .map_err(|_| Error::Unavailable)?;
    let (_, value) = Api::decode(response, "workers logs").await?;
    let version = read(req, &value, now)?;
    if let Some(id) = version.as_deref() {
        super::addresses::verify(provider, req, token, id).await?;
        confirm_traffic(provider, req, token, id).await?;
    }
    Ok(version)
}

// A late log can describe a correctly served check of an obsolete deployment.
// Re-read both active deployments after the log and independent address checks.
async fn confirm_traffic(
    provider: &Cloudflare,
    req: &InvocationRequest<'_>,
    token: &str,
    version: &str,
) -> Result<(), Error> {
    use super::{addresses::metadata, deploy::exact};
    let p = req.plan();
    let root = format!(
        "{}/accounts/{}/workers/scripts",
        provider.base,
        req.account()
    );
    let gateway = metadata(provider, format!("{root}/{}/deployments", p.gateway), token).await?;
    let head = &gateway["deployments"][0];
    let id = head["id"]
        .as_str()
        .filter(|v| valid_version(v))
        .ok_or(Error::Conflict("missing gateway deployment"))?;
    exact(head, id, &p.gateway_version, None)?;
    let live = metadata(provider, format!("{root}/{}/deployments", p.script), token).await?;
    let receipt = &live["deployments"][0];
    if receipt["annotations"]["workers/message"] != p.hash()? || version == p.version {
        return Err(Error::Conflict("unconfirmed candidate or deployment"));
    }
    exact(
        receipt,
        &req.invocation().deployment,
        version,
        req.invocation().staged.then_some(p.version.as_str()),
    )
}

fn read(req: &InvocationRequest<'_>, value: &Value, now: i64) -> Result<Option<String>, Error> {
    let invalid = || Error::Conflict("ambiguous worker invocation");
    let result = &value["events"];
    let rows = result["events"].as_array().ok_or_else(invalid)?;
    if rows.is_empty() && result["count"] == 0 {
        return Ok(None);
    }
    let [row] = rows.as_slice() else {
        return Err(invalid());
    };
    let meta = &row["$metadata"];
    let worker = &row["$workers"];
    let event = &worker["event"];
    let request = &event["request"];
    let check = req.invocation();
    let start = check.issued_at.saturating_mul(1000);
    let stamp = row["timestamp"].as_i64().ok_or_else(invalid)?;
    let headers = request["headers"].as_object().ok_or_else(invalid)?;
    let mut ids = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("x-ever-probe-id"));
    if result["count"] != 1
        || !(0..WINDOW).contains(&stamp.saturating_sub(start))
        || stamp / 1000 > now
        || meta["type"] != "cf-worker-event"
        || meta["account"] != req.account()
        || meta["requestId"].as_str().is_none_or(str::is_empty)
        || worker["scriptName"] != req.script()
        || worker["eventType"] != "fetch"
        || worker["outcome"] != "ok"
        || worker["truncated"] == true
        || !worker["preview"].is_null()
        || request["method"] != "GET"
        || request["url"] != format!("https://{}{}", check.host, check.path)
        || event["response"]["status"] != check.status
        || ids.next().is_none_or(|(_, v)| v != &check.id)
        || ids.next().is_some()
    {
        return Err(invalid());
    }
    worker["scriptVersion"]["id"]
        .as_str()
        .filter(|id| valid_version(id))
        .map(|id| Some(id.to_owned()))
        .ok_or_else(invalid)
}
