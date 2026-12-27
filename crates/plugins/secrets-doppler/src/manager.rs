//! Doppler as an **external secret manager** a workspace binds (spec 030 / H09 decision 19): keys
//! that live in a Doppler config and are read only at deploy.
//!
//! A binding's settings are `{"project": "<doppler project>"}` and its credential a Doppler
//! token that may read that project. A reference `ext:<binding>/<config>#<NAME>` reads secret
//! `NAME` of config `<config>` (`prd`, `stg`, …). Calls go to the one Doppler API this plugin may
//! reach (its manifest's host, or the operator's `api_base`): a binding names no address.
//!
//! Doppler keeps no version of a single secret that can be read back, so a key's **version** is
//! a fingerprint of its value keyed with the binding's own token (whoever holds the token can
//! read the value anyway; nobody else learns anything from the fingerprint). It changes when the
//! value does, which is what the drift check needs; a pinned fingerprint that no longer matches
//! is a version that is gone, so the current value is used and the caller is told.

use std::collections::BTreeMap;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_secrets_api::{
    ExternalBinding, ExternalValue, SecretMeta, SecretTarget, SecretValue, SecretsBackend,
    SecretsError,
};
use serde::Deserialize;
use serde_json::Value;

use crate::{upstream, valid_slug};

/// A binding's own settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bound {
    project: String,
}

/// The manager.
pub(crate) struct DopplerManager {
    pub(crate) http: reqwest::Client,
    pub(crate) base: String,
}

fn invalid(message: impl Into<String>) -> SecretsError {
    SecretsError::Other(OneError::invalid(message.into()))
}

fn bound(config: &Value) -> Result<Bound, SecretsError> {
    let bound: Bound = serde_json::from_value(config.clone())
        .map_err(|e| invalid(format!("invalid-binding: {e}")))?;
    if !valid_slug(&bound.project) {
        return Err(invalid(
            "invalid-binding: `project` is a Doppler project name (letters, digits, `-`, `_`)",
        ));
    }
    Ok(bound)
}

/// A value's version: a fingerprint keyed with the binding's token (see the module's note).
fn fingerprint(token: &SecretValue, value: &str) -> String {
    let mut hex = ever_one_crypto::hmac_sha256_hex(token.expose().as_bytes(), value.as_bytes());
    hex.truncate(32);
    hex
}

impl DopplerManager {
    async fn get(
        &self,
        binding: &ExternalBinding,
        path: &str,
        endpoint: &str,
        extra: &[(&str, &str)],
    ) -> Result<(Value, SecretValue), SecretsError> {
        let bound = bound(&binding.config)?;
        if !valid_slug(path) {
            return Err(invalid(
                "a Doppler reference names a config before `#` (`ext:<binding>/<config>#<NAME>`)",
            ));
        }
        let Some(token) = binding.credential.clone() else {
            return Err(SecretsError::TokenUnavailable(
                "the binding has no token".into(),
            ));
        };
        let mut query: Vec<(&str, &str)> =
            vec![("project", bound.project.as_str()), ("config", path)];
        query.extend_from_slice(extra);
        let response = self
            .http
            .get(format!(
                "{}/v3/configs/config/secrets/{endpoint}",
                self.base
            ))
            .query(&query)
            .bearer_auth(token.expose())
            .send()
            .await
            .map_err(|e| upstream(format!("unreachable: {}", e.without_url())))?;
        let status = response.status();
        let body = response.json::<Value>().await.unwrap_or(Value::Null);
        match status.as_u16() {
            200 => Ok((body, token)),
            401 | 403 => Err(SecretsError::TokenUnavailable(
                "Doppler refused the binding's token".into(),
            )),
            404 => Err(SecretsError::Other(OneError::not_found(
                "no such Doppler project or config",
            ))),
            other => Err(upstream(format!("status {other}"))),
        }
    }
}

fn not_a_store(what: &str) -> SecretsError {
    SecretsError::Unsupported(format!(
        "a bound Doppler is read by reference only: it cannot {what}"
    ))
}

#[async_trait]
impl SecretsBackend for DopplerManager {
    fn id(&self) -> &'static str {
        ever_one_secrets_api::ids::DOPPLER
    }

    fn readable(&self) -> bool {
        true
    }

    async fn list(
        &self,
        _target: &SecretTarget,
        _environment: Option<&str>,
    ) -> Result<Vec<SecretMeta>, SecretsError> {
        Err(not_a_store("list a project's secrets"))
    }

    async fn set(
        &self,
        _target: &SecretTarget,
        _environment: &str,
        _name: &str,
        _value: &SecretValue,
    ) -> Result<(), SecretsError> {
        Err(not_a_store("store a value"))
    }

    async fn delete(
        &self,
        _target: &SecretTarget,
        _environment: &str,
        _name: &str,
    ) -> Result<bool, SecretsError> {
        Err(not_a_store("delete a value"))
    }

    async fn resolve(
        &self,
        _target: &SecretTarget,
        _environment: &str,
        _names: &[String],
    ) -> Result<BTreeMap<String, SecretValue>, SecretsError> {
        Err(not_a_store("resolve a project's secrets"))
    }

    fn check_binding(&self, config: &Value) -> Result<(), SecretsError> {
        bound(config).map(|_| ())
    }

    async fn resolve_ref(
        &self,
        binding: &ExternalBinding,
        path: &str,
        key: &str,
        version: Option<&str>,
    ) -> Result<ExternalValue, SecretsError> {
        let (body, token) = self
            .get(
                binding,
                path,
                "download",
                &[("format", "json"), ("include_dynamic_secrets", "false")],
            )
            .await?;
        let Some(value) = body.get(key).and_then(Value::as_str) else {
            return Err(SecretsError::Other(OneError::not_found(format!(
                "the config has no secret `{key}`"
            ))));
        };
        let current = fingerprint(&token, value);
        if version.is_some_and(|pinned| pinned != current) {
            // Doppler cannot give an earlier value back.
            return Err(SecretsError::Other(OneError::not_found(
                "no such version of the secret",
            )));
        }
        Ok(ExternalValue {
            value: SecretValue::new(value),
            version: current,
        })
    }

    async fn list_keys(
        &self,
        binding: &ExternalBinding,
        path: &str,
    ) -> Result<Vec<String>, SecretsError> {
        let (body, _) = self.get(binding, path, "names", &[]).await?;
        let mut keys: Vec<String> = body
            .get("names")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            // Doppler's own variables are not the team's.
            .filter(|n| !n.starts_with("DOPPLER_"))
            .map(str::to_owned)
            .collect();
        keys.sort();
        Ok(keys)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "a failed unwrap is the test failing")]
mod tests {
    use ever_one_secrets_api::SecretValue;
    use serde_json::json;

    use super::{bound, fingerprint};

    /// A binding names a Doppler project and nothing else (an address would be a way out).
    #[test]
    fn a_binding_names_a_project_only() {
        assert_eq!(
            bound(&json!({ "project": "shop-api" })).unwrap().project,
            "shop-api"
        );
        for bad in [
            json!({}),
            json!({ "project": "" }),
            json!({ "project": "has space" }),
            json!({ "project": "a/b" }),
            json!({ "project": "shop", "api_base": "https://evil.example" }),
            json!({ "project": "shop", "token": "dp.st.x" }),
        ] {
            assert!(bound(&bad).is_err(), "{bad}");
        }
    }

    /// A version is a fingerprint keyed with the token: it follows the value, differs under
    /// another token, and is not the value's plain hash.
    #[test]
    fn a_version_follows_the_value_and_needs_the_token() {
        let token = SecretValue::new("dp.st.prd.token");
        let one = fingerprint(&token, "value-one");
        assert_eq!(one, fingerprint(&token, "value-one"));
        assert_ne!(one, fingerprint(&token, "value-two"));
        assert_ne!(
            one,
            fingerprint(&SecretValue::new("dp.st.other"), "value-one")
        );
        assert_eq!(one.len(), 32);
        assert!(!one.contains("value"));
    }
}
