//! The deployment's own Terms and Privacy Policy, which the sign-in pages link to.
//!
//! Anyone can run Ever One, so there is no default address: the operator names the two pages
//! (`ONE_TERMS_URL` and `ONE_PRIVACY_URL`, or `terms_url` and `privacy_url` in this plugin's
//! config). Without an address the pages do not mention that document, since nobody could open it.

use axum::http::Uri;
use ever_one_plugin_api::{PluginError, PluginResult};
use serde::{Deserialize, Serialize};

use crate::MANIFEST;

pub(crate) const TERMS_URL: &str = "ONE_TERMS_URL";
pub(crate) const PRIVACY_URL: &str = "ONE_PRIVACY_URL";

/// The two addresses, as `GET /v1/auth/providers` answers them: absent when not set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct LegalLinks {
    #[serde(skip_serializing_if = "Option::is_none")]
    terms_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    privacy_url: Option<String>,
}

impl LegalLinks {
    /// The plugin's config first, then the environment through `env`.
    pub(crate) fn from_settings(
        config: &serde_json::Value,
        env: impl Fn(&str) -> Option<String>,
    ) -> PluginResult<Self> {
        let configured: Self = if config.is_null() {
            Self::default()
        } else {
            serde_json::from_value(config.clone())
                .map_err(|e| PluginError::config(MANIFEST.id, e))?
        };
        Ok(Self {
            terms_url: web_address(TERMS_URL, configured.terms_url.or_else(|| env(TERMS_URL))),
            privacy_url: web_address(
                PRIVACY_URL,
                configured.privacy_url.or_else(|| env(PRIVACY_URL)),
            ),
        })
    }
}

/// `value` when a browser can open it. Anything else is left out and logged: a link that does not
/// open is worse than no link, and a typing error here must not stop anyone from signing in.
fn web_address(setting: &str, value: Option<String>) -> Option<String> {
    let value = value?.trim().to_owned();
    if value.is_empty() {
        return None;
    }
    let is_web = value
        .parse::<Uri>()
        .is_ok_and(|uri| matches!(uri.scheme_str(), Some("http" | "https")));
    if !is_web {
        tracing::warn!(
            setting,
            "{setting} is not an http(s) address: the sign-in pages leave that document out"
        );
        return None;
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{LegalLinks, PRIVACY_URL, TERMS_URL};

    const TERMS: &str = "https://example.com/terms";
    const PRIVACY: &str = "https://example.com/privacy";

    fn links(config: &Value, env: &[(&str, &str)]) -> Value {
        let env = |name: &str| {
            env.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        };
        serde_json::to_value(LegalLinks::from_settings(config, env).unwrap()).unwrap()
    }

    #[test]
    fn nothing_set_names_nothing() {
        for config in [Value::Null, json!({})] {
            assert_eq!(links(&config, &[]), json!({}));
        }
        assert_eq!(
            links(&Value::Null, &[(TERMS_URL, ""), (PRIVACY_URL, " ")]),
            json!({}),
            "an empty variable is not set"
        );
    }

    #[test]
    fn the_environment_names_either_or_both() {
        assert_eq!(
            links(&Value::Null, &[(TERMS_URL, TERMS), (PRIVACY_URL, PRIVACY)]),
            json!({ "terms_url": TERMS, "privacy_url": PRIVACY })
        );
        assert_eq!(
            links(&Value::Null, &[(TERMS_URL, TERMS)]),
            json!({ "terms_url": TERMS })
        );
    }

    #[test]
    fn the_plugin_config_wins_over_the_environment() {
        assert_eq!(
            links(
                &json!({ "terms_url": TERMS }),
                &[
                    (TERMS_URL, "https://other.example.com"),
                    (PRIVACY_URL, PRIVACY)
                ]
            ),
            json!({ "terms_url": TERMS, "privacy_url": PRIVACY })
        );
    }

    #[test]
    fn an_address_no_browser_opens_is_left_out() {
        for bad in [
            "javascript:alert(1)",
            "/terms",
            "example.com/terms",
            "ftp://example.com/terms",
        ] {
            assert_eq!(
                links(&Value::Null, &[(TERMS_URL, bad), (PRIVACY_URL, PRIVACY)]),
                json!({ "privacy_url": PRIVACY }),
                "{bad}"
            );
        }
    }
}
