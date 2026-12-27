//! OpenBao (or Vault) KV v2 as an **external secret manager** a workspace binds (spec 030 / H09
//! decision 19): keys that live there and are read only at deploy.
//!
//! Unlike the backend in `lib.rs` (the operator's own OpenBao, where Ever One stores values), a
//! binding's address and token come from a customer. Every call therefore goes through the
//! public-only client (`ever_one_outbound::public`): `https` only, never a private, loopback or
//! link-local address, no redirects, bounded time and size. An operator whose OpenBao is on a
//! private network sets `"allow_private": true`; a loopback installation (development, tests)
//! may use `http://localhost`.
//!
//! A binding's settings: `{"addr": "https://bao.example:8200", "mount": "secret",
//! "namespace": "team-a"}` (`mount` defaults to `secret`, `namespace` is optional); its
//! credential is a token. A reference `ext:<binding>/<path>#<key>` reads field `<key>` of the KV
//! entry at `<mount>/data/<path>`; the version is KV v2's.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_outbound::public;
use ever_one_secrets_api::{
    ExternalBinding, ExternalValue, SecretMeta, SecretTarget, SecretValue, SecretsBackend,
    SecretsError,
};
use serde::Deserialize;
use serde_json::Value;

use crate::{segment, upstream};

/// The most one KV entry may weigh (an entry holds a handful of keys).
const MAX_ENTRY_BYTES: usize = 1024 * 1024;

/// A binding's own settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bound {
    addr: String,
    #[serde(default = "default_mount")]
    mount: String,
    #[serde(default)]
    namespace: Option<String>,
}

fn default_mount() -> String {
    "secret".into()
}

/// The manager.
pub(crate) struct OpenBaoManager {
    http: reqwest::Client,
    /// The installation answers on a loopback URL (development, tests).
    loopback: bool,
    /// The operator allows private addresses (an on-premises OpenBao).
    allow_private: bool,
}

fn invalid(message: impl Into<String>) -> SecretsError {
    SecretsError::Other(OneError::invalid(message.into()))
}

impl OpenBaoManager {
    /// A manager whose calls take at most `timeout`.
    ///
    /// # Errors
    /// When the TLS backend cannot be set up.
    pub(crate) fn new(
        loopback: bool,
        allow_private: bool,
        timeout: Duration,
    ) -> Result<Self, reqwest::Error> {
        Ok(Self {
            http: public::client(allow_private || loopback, timeout)?,
            loopback,
            allow_private,
        })
    }

    fn bound(&self, config: &Value) -> Result<(Bound, String), SecretsError> {
        let bound: Bound = serde_json::from_value(config.clone())
            .map_err(|e| invalid(format!("invalid-binding: {e}")))?;
        // A loopback installation may name a local host (`check_url` lets `localhost` through);
        // it does not make every reserved address bindable, the metadata range above all, and
        // neither does `allow_private`.
        let url = public::check_url(&bound.addr, self.loopback, self.allow_private)
            .map_err(|e| invalid(format!("invalid-binding: `addr`: {e}")))?;
        if url.query().is_some() || !matches!(url.path(), "" | "/") {
            return Err(invalid(
                "invalid-binding: `addr` is the server's address, without a path or a query",
            ));
        }
        for part in bound.mount.split('/') {
            segment(part).map_err(|_| invalid("invalid-binding: `mount` is a mount path"))?;
        }
        if let Some(namespace) = &bound.namespace {
            for part in namespace.split('/') {
                segment(part)
                    .map_err(|_| invalid("invalid-binding: `namespace` is a namespace path"))?;
            }
        }
        let base = bound.addr.trim_end_matches('/').to_owned();
        Ok((bound, base))
    }

    /// The KV v2 entry at `path` (at `version`, or the latest): its data and its version.
    async fn entry(
        &self,
        binding: &ExternalBinding,
        path: &str,
        version: Option<&str>,
    ) -> Result<(serde_json::Map<String, Value>, String), SecretsError> {
        let (bound, base) = self.bound(&binding.config)?;
        if path.is_empty() {
            return Err(invalid("an OpenBao reference needs a path before `#`"));
        }
        for part in path.split('/') {
            segment(part)?;
        }
        let Some(token) = &binding.credential else {
            return Err(SecretsError::TokenUnavailable(
                "the binding has no token".into(),
            ));
        };
        let mut request = self
            .http
            .get(format!("{base}/v1/{}/data/{path}", bound.mount))
            .header("X-Vault-Token", token.expose());
        if let Some(namespace) = &bound.namespace {
            request = request.header("X-Vault-Namespace", namespace);
        }
        if let Some(version) = version {
            // KV v2 versions are positive numbers; anything else was never one of ours.
            let Ok(n) = version.parse::<u64>() else {
                return Err(SecretsError::Other(OneError::not_found(
                    "no such version of the secret",
                )));
            };
            request = request.query(&[("version", n)]);
        }
        let response = request
            .send()
            .await
            .map_err(|e| upstream(public::reason(&e)))?;
        match response.status().as_u16() {
            200 => {}
            // A version that was deleted or destroyed, or a path that holds nothing.
            404 => {
                return Err(SecretsError::Other(OneError::not_found(
                    "no such secret, or no such version of it",
                )));
            }
            401 | 403 => {
                return Err(SecretsError::TokenUnavailable(
                    "the binding's token was refused".into(),
                ));
            }
            status => return Err(upstream(format!("status {status}"))),
        }
        let body = public::read_capped(response, MAX_ENTRY_BYTES)
            .await
            .map_err(upstream)?;
        let body: Value = serde_json::from_slice(&body).map_err(upstream)?;
        let data = body["data"]["data"]
            .as_object()
            .cloned()
            // A deleted version answers 200 with `data: null` on some servers.
            .ok_or_else(|| {
                SecretsError::Other(OneError::not_found(
                    "no such secret, or no such version of it",
                ))
            })?;
        let version = match &body["data"]["metadata"]["version"] {
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            _ => return Err(upstream("the answer has no version")),
        };
        Ok((data, version))
    }
}

fn not_a_store(what: &str) -> SecretsError {
    SecretsError::Unsupported(format!(
        "a bound OpenBao is read by reference only: it cannot {what}"
    ))
}

#[async_trait]
impl SecretsBackend for OpenBaoManager {
    fn id(&self) -> &'static str {
        ever_one_secrets_api::ids::OPENBAO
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
    ) -> Result<std::collections::BTreeMap<String, SecretValue>, SecretsError> {
        Err(not_a_store("resolve a project's secrets"))
    }

    fn check_binding(&self, config: &Value) -> Result<(), SecretsError> {
        self.bound(config).map(|_| ())
    }

    async fn resolve_ref(
        &self,
        binding: &ExternalBinding,
        path: &str,
        key: &str,
        version: Option<&str>,
    ) -> Result<ExternalValue, SecretsError> {
        let (data, version) = self.entry(binding, path, version).await?;
        let value = match data.get(key) {
            Some(Value::String(s)) => s.clone(),
            // A number or a flag is delivered as its text; a structure as its JSON.
            Some(Value::Null) | None => {
                return Err(SecretsError::Other(OneError::not_found(format!(
                    "the secret has no key `{key}`"
                ))));
            }
            Some(other) => other.to_string(),
        };
        Ok(ExternalValue {
            value: SecretValue::new(value),
            version,
        })
    }

    async fn list_keys(
        &self,
        binding: &ExternalBinding,
        path: &str,
    ) -> Result<Vec<String>, SecretsError> {
        let (data, _) = self.entry(binding, path, None).await?;
        let mut keys: Vec<String> = data.keys().cloned().collect();
        keys.sort();
        Ok(keys)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "a failed unwrap is the test failing")]
mod tests {
    use std::time::Duration;

    use ever_one_secrets_api::SecretsBackend as _;
    use serde_json::json;

    use super::OpenBaoManager;

    fn manager(loopback: bool, allow_private: bool) -> OpenBaoManager {
        OpenBaoManager::new(loopback, allow_private, Duration::from_secs(5)).unwrap()
    }

    /// A binding's address is a customer's: only a public `https` server, unless the operator
    /// allows private ones or, on a loopback installation, it is the local host (each refusal
    /// next to the setting that allows it).
    #[test]
    fn a_binding_address_is_public_https_unless_the_operator_says_otherwise() {
        let hosted = manager(false, false);
        assert!(
            hosted
                .check_binding(&json!({ "addr": "https://bao.example.com:8200" }))
                .is_ok()
        );
        for bad in [
            json!({ "addr": "http://bao.example.com:8200" }),
            json!({ "addr": "https://127.0.0.1:8200" }),
            json!({ "addr": "https://10.0.0.5:8200" }),
            json!({ "addr": "https://169.254.169.254" }),
            json!({ "addr": "https://[::1]:8200" }),
            json!({ "addr": "http://localhost:8200" }),
            json!({ "addr": "https://user:pass@bao.example.com" }),
            json!({ "addr": "https://bao.example.com/v1/secret" }),
            json!({ "addr": "https://bao.example.com/?x=1" }),
            json!({ "addr": "ftp://bao.example.com" }),
            json!({ "addr": "bao.example.com" }),
            json!({ "addr": "https://bao.example.com", "mount": "../sys" }),
            json!({ "addr": "https://bao.example.com", "namespace": "a/../b" }),
            json!({ "addr": "https://bao.example.com", "token": "x" }),
            json!({}),
        ] {
            assert!(hosted.check_binding(&bad).is_err(), "{bad}");
        }
        let on_premises = manager(false, true);
        assert!(
            on_premises
                .check_binding(&json!({ "addr": "https://10.0.0.5:8200", "mount": "kv/team" }))
                .is_ok()
        );
        assert!(
            on_premises
                .check_binding(&json!({ "addr": "http://10.0.0.5:8200" }))
                .is_err(),
            "still https"
        );
        // Private, but never link-local or a metadata address.
        for bad in [
            json!({ "addr": "https://169.254.169.254" }),
            json!({ "addr": "https://[fd00:ec2::254]" }),
            json!({ "addr": "https://[fe80::1]:8200" }),
        ] {
            assert!(on_premises.check_binding(&bad).is_err(), "{bad}");
        }
        let local = manager(true, false);
        assert!(
            local
                .check_binding(&json!({ "addr": "http://localhost:8200", "namespace": "team-a" }))
                .is_ok()
        );
        // A loopback installation reaches its own host, not every reserved address.
        for bad in [
            json!({ "addr": "https://169.254.169.254" }),
            json!({ "addr": "https://10.0.0.5:8200" }),
        ] {
            assert!(local.check_binding(&bad).is_err(), "{bad}");
        }
    }
}
