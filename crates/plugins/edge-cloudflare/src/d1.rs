//! A single prepared D1 statement. Do not retry an uncertain lease operation.
use super::{
    Cloudflare,
    client::{Api, valid_version},
};
use ever_one_edge_cloud_api::{LedgerRequest, LedgerStatement, ProviderError as Error, Reading};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
struct Row {
    now: i64,
    fence: u64,
    until: i64,
}

fn read(value: &Value, operation: LedgerStatement) -> Result<Option<Reading>, Error> {
    let malformed = || Error::Conflict("ambiguous account ledger reply");
    let [query] = value.as_array().ok_or_else(malformed)?.as_slice() else {
        return Err(malformed());
    };
    if query["success"] != true || !query["error"].is_null() {
        return Err(malformed());
    }
    let rows = query["results"].as_array().ok_or_else(malformed)?;
    let [row] = rows.as_slice() else {
        return if rows.is_empty() {
            Ok(None)
        } else {
            Err(malformed())
        };
    };
    let Row { now, fence, until } = serde_json::from_value(row.clone()).map_err(|_| malformed())?;
    // D1 numbers travel in JSON. Do not use a rounded fence to authorize a write.
    let safe = 9_007_199_254_740_991;
    if now <= 0
        || now > safe
        || until > safe
        || fence > safe.cast_unsigned()
        || match operation {
            LedgerStatement::Inspect => fence != 0 || until != 0,
            LedgerStatement::Confirm => fence == 0 || until != 0,
            LedgerStatement::Claim | LedgerStatement::Renew | LedgerStatement::Settle => {
                fence == 0 || !(1..=120).contains(&until.saturating_sub(now))
            }
        }
    {
        return Err(malformed());
    }
    Ok(Some(Reading {
        now,
        generation: fence,
        until,
    }))
}

pub(super) async fn query(
    provider: &Cloudflare,
    request: &LedgerRequest<'_>,
) -> Result<Option<Reading>, Error> {
    let scope = request.scope();
    if !valid_version(&scope.database)
        || scope.account.len() != 32
        || !scope.account.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(Error::Refused("invalid ledger database or account"));
    }
    let token = request
        .credential()
        .get("token")
        .ok_or(Error::Unauthorized)?
        .expose();
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(Error::Unauthorized);
    }
    let endpoint = format!(
        "{}/accounts/{}/d1/database/{}/query",
        provider.base, scope.account, scope.database
    );
    let query = json!({"sql":request.statement().sql(),"params":request.params()});
    let response = provider
        .http
        .post(endpoint)
        .bearer_auth(token)
        .header("Content-Type", "application/json")
        .body(query.to_string())
        .send()
        .await
        .map_err(|_| Error::Unavailable)?;
    let (_, value) = Api::decode(response, "d1").await?;
    read(&value, request.statement())
}
