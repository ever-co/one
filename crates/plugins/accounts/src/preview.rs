//! A single read without a connection, stored credential, discovery item or background job.
//! The audit record stores only who requested a preview of which provider.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use ever_one_account_api::{Credential, InventoryPreview, ProviderObject, kinds};
use ever_one_core::{OneError, Principal};
use ever_one_plugin_api::ActionContext;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::errors::{self, Reason};
use crate::{Deps, connect, store};

const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_ITEMS: usize = 500;

pub(crate) fn schema() -> Value {
    json!({"type":"object","additionalProperties":false,"required":["provider","fields"],
        "properties":{
            "provider":{"type":"string","minLength":1,"maxLength":40},
            "fields":{"type":"object","writeOnly":true,"additionalProperties":false,
                "required":["token"],
                "properties":{"token":{"type":"string","writeOnly":true,"minLength":1,"maxLength":256}}}
        }
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    provider: String,
    fields: Fields,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    token: String,
}

fn request(input: Value) -> Result<(String, Credential), OneError> {
    let Request { provider, fields } = serde_json::from_value(input)
        .map_err(|_| errors::invalid("invalid inventory preview request"))?;
    if !ever_one_account_api::valid_provider_id(&provider)
        || !(1..=256).contains(&fields.token.len())
        || !fields.token.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(errors::invalid("invalid provider or preview token"));
    }
    Ok((provider, Credential::new().with("token", fields.token)))
}

fn invalid_reply() -> OneError {
    errors::refuse(
        Reason::ProviderUnavailable,
        "incomplete or invalid inventory",
    )
}

fn response(
    provider: &str,
    credential: &Credential,
    rows: Vec<ProviderObject>,
) -> Result<Value, OneError> {
    if rows.len() > MAX_ITEMS {
        return Err(invalid_reply());
    }
    let token = credential.get("token").ok_or_else(invalid_reply)?.expose();
    let safe = |s: &str| {
        !s.is_empty() && s.len() <= 253 && !s.chars().any(char::is_control) && !s.contains(token)
    };
    let mut seen = BTreeSet::new();
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        if row.kind != kinds::SERVER
            || !safe(&row.native_id)
            || !safe(&row.name)
            || !seen.insert(row.native_id.clone())
        {
            return Err(invalid_reply());
        }
        let mut facts = serde_json::Map::new();
        for (key, value) in row.facts {
            match (key.as_str(), &value) {
                ("region" | "size" | "architecture" | "status" | "ipv4", Value::String(s))
                    if safe(s) => {}
                ("vcpus" | "memory_gb" | "disk_gb", Value::Number(n)) if safe(&n.to_string()) => {}
                (
                    "region" | "size" | "architecture" | "status" | "ipv4" | "vcpus" | "memory_gb"
                    | "disk_gb",
                    _,
                ) => return Err(invalid_reply()),
                _ => continue,
            }
            facts.insert(key, value);
        }
        items.push(json!({"kind":kinds::SERVER,"id":row.native_id,"name":row.name,"facts":facts}));
    }
    Ok(json!({"mode":"preview","provider":provider,"items":items}))
}

async fn read(provider: &dyn InventoryPreview, credential: &Credential) -> Result<Value, OneError> {
    let rows = tokio::time::timeout(
        TIMEOUT,
        provider.preview(credential, Instant::now() + TIMEOUT),
    )
    .await
    .map_err(|_| {
        errors::refuse(
            Reason::ProviderUnavailable,
            "the inventory preview timed out",
        )
    })?
    .map_err(|error| {
        errors::from_provider(
            &error,
            "the provider could not return a complete server inventory",
        )
    })?;
    response(provider.id(), credential, rows)
}

pub(crate) async fn run(deps: &Deps, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
    if !matches!(
        cx.principal,
        Principal::Account { .. } | Principal::WorkspaceSession { .. } | Principal::ApiKey { .. }
    ) {
        return Err(OneError::forbidden(
            "a person or an authorized API client is required",
        ));
    }
    let (id, credential) = request(input)?;
    let preview = deps
        .previews
        .get(&id)
        .ok_or_else(|| OneError::not_found("inventory preview is unavailable"))?;
    connect::check_limit(deps, cx.workspace).await?;
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    store::audit(
        &mut tx,
        &cx.principal,
        cx.workspace,
        "accounts.preview",
        preview.id(),
        json!({}),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    read(preview.as_ref(), &credential).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use ever_one_account_api::{AccountError, InventoryPreviews};
    use std::sync::Arc;

    const SENTINEL: &str = "preview-token-sentinel";

    fn server() -> ProviderObject {
        ProviderObject::new(kinds::SERVER, "123", "test.example")
            .fact("region", "fsn1")
            .fact("private_ipv4", "192.0.2.1")
            .fact("user_data", SENTINEL)
            .fact("memory_gb", 4)
    }

    struct Fixture(bool);

    #[async_trait]
    impl InventoryPreview for Fixture {
        fn id(&self) -> &'static str {
            "fixture"
        }
        fn title(&self) -> &'static str {
            "Fixture"
        }
        async fn preview(
            &self,
            _: &Credential,
            _: Instant,
        ) -> Result<Vec<ProviderObject>, AccountError> {
            if self.0 {
                Ok(vec![server()])
            } else {
                Err(AccountError::Unauthorized(SENTINEL.into()))
            }
        }
    }

    #[tokio::test]
    async fn preview_registers_separately_and_exposes_only_selected_facts() {
        let previews = InventoryPreviews::default();
        previews.register(Arc::new(Fixture(true))).unwrap();
        assert!(previews.register(Arc::new(Fixture(false))).is_err());
        let (_, credential) =
            request(json!({"provider":"fixture","fields":{"token":SENTINEL}})).unwrap();
        let data = read(previews.get("fixture").unwrap().as_ref(), &credential)
            .await
            .unwrap();
        assert_eq!(
            data,
            json!({"mode":"preview","provider":"fixture","items":[{
                "kind":"cloud.server","id":"123","name":"test.example","facts":{"region":"fsn1","memory_gb":4}
            }]})
        );
        assert!(
            !read(&Fixture(false), &credential)
                .await
                .unwrap_err()
                .to_string()
                .contains(SENTINEL)
        );
    }

    #[test]
    fn rejects_partial_untrusted_and_reflected_data() {
        let credential = Credential::new().with("token", SENTINEL);
        for rows in [
            vec![server(), server()],
            vec![server().fact("region", json!({"token":SENTINEL}))],
            vec![server().fact("size", SENTINEL)],
            vec![ProviderObject::new(kinds::SERVER, "1", SENTINEL)],
            vec![ProviderObject::new(kinds::SANDBOX, "1", "test")],
        ] {
            let error = response("fixture", &credential, rows).unwrap_err();
            assert!(!error.to_string().contains(SENTINEL));
        }
    }

    #[test]
    fn accepts_only_the_declared_secret_and_redacts_it() {
        let input = json!({"provider":"fixture","fields":{"token":SENTINEL}});
        ever_one_plugin_api::schema::validate(&schema(), &input).unwrap();
        let scrubbed = ever_one_plugin_api::schema::redact_write_only(&schema(), &input);
        assert!(!scrubbed.to_string().contains(SENTINEL));
        for fields in [
            json!({"token":""}),
            json!({"token":"invalid token"}),
            json!({"token":"x".repeat(257)}),
            json!({"token":SENTINEL,"password":"x"}),
        ] {
            assert!(request(json!({"provider":"fixture","fields":fields})).is_err());
        }
    }
}
