//! A channel's credentials (spec 038 / H17 decision 5): split from its configuration by the
//! kind's `secret_fields`, sealed with `ONE_SEAL_KEYS` under the AAD `notify:<channel id>` (the
//! `sealed_columns` entry `ever-one reseal` moves), and never answered: a read shows each one as
//! `…last4`. The `notifications.channels.create|update` actions write through [`split`] and
//! [`store`] and read through [`masked_of`].

use std::collections::BTreeMap;

use ever_one_core::{OneError, Sealing};
use ever_one_db::{DbError, PgConnection, PgPool};
use ever_one_notify_api::NotifyChannel;
use serde_json::{Map, Value};

use crate::deliver::secret_aad;

/// A channel's input, split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Split {
    /// What is stored as plain configuration.
    pub config: Value,
    /// What is sealed.
    pub secrets: BTreeMap<String, String>,
}

/// Splits a channel's input into its plain configuration and its secrets, by `provider`'s
/// `secret_fields`.
///
/// # Errors
/// The input is not an object, or a secret is not a string.
pub fn split(provider: &dyn NotifyChannel, input: &Value) -> Result<Split, String> {
    let Some(object) = input.as_object() else {
        return Err("a channel's configuration is an object".into());
    };
    let mut config = Map::new();
    let mut secrets = BTreeMap::new();
    for (key, value) in object {
        if provider.secret_fields().contains(&key.as_str()) {
            let Some(text) = value.as_str() else {
                return Err(format!("`{key}` is a string"));
            };
            secrets.insert(key.clone(), text.to_owned());
        } else {
            config.insert(key.clone(), value.clone());
        }
    }
    Ok(Split {
        config: Value::Object(config),
        secrets,
    })
}

/// Seals `secrets` for `channel` (`None` when there are none).
///
/// # Errors
/// When they cannot be sealed.
pub fn seal(
    keys: &dyn Sealing,
    channel: &str,
    secrets: &BTreeMap<String, String>,
) -> Result<Option<String>, OneError> {
    if secrets.is_empty() {
        return Ok(None);
    }
    let plain = serde_json::to_string(secrets).map_err(|e| OneError::internal(e.to_string()))?;
    keys.seal_text(&plain, &secret_aad(channel)).map(Some)
}

/// Seals and stores `secrets` as `channel`'s.
///
/// # Errors
/// When they cannot be sealed or written.
pub async fn store(
    conn: &mut PgConnection,
    keys: &dyn Sealing,
    channel: &str,
    secrets: &BTreeMap<String, String>,
) -> Result<(), OneError> {
    let sealed = seal(keys, channel, secrets)?;
    sqlx::query("UPDATE p_notifications.channels SET secret_sealed = $2 WHERE id = $1")
        .bind(channel)
        .bind(sealed)
        .execute(conn)
        .await
        .map_err(|e| OneError::from(DbError::sql(e)))?;
    Ok(())
}

/// The shortest secret whose last four characters are shown.
const SHOWN_FROM: usize = 12;

/// How a secret is shown: `…` and its last four characters, or `…` alone when it is short.
#[must_use]
pub fn mask(secret: &str) -> String {
    let count = secret.chars().count();
    if count < SHOWN_FROM {
        return "…".into();
    }
    let tail: String = secret.chars().skip(count - 4).collect();
    format!("…{tail}")
}

/// Every secret of a channel, masked.
#[must_use]
pub fn masked(secrets: &BTreeMap<String, String>) -> Value {
    secrets
        .iter()
        .map(|(k, v)| (k.clone(), Value::String(mask(v))))
        .collect::<Map<_, _>>()
        .into()
}

/// `channel`'s secrets as a read answers them: masked (an empty object when it has none or the
/// channel does not exist).
///
/// # Errors
/// When the row cannot be read or its secrets cannot be opened.
pub async fn masked_of(
    pool: &PgPool,
    keys: &dyn Sealing,
    channel: &str,
) -> Result<Value, OneError> {
    let sealed: Option<String> =
        sqlx::query_scalar("SELECT secret_sealed FROM p_notifications.channels WHERE id = $1")
            .bind(channel)
            .fetch_optional(pool)
            .await
            .map_err(|e| OneError::from(DbError::sql(e)))?
            .flatten();
    let Some(sealed) = sealed else {
        return Ok(Value::Object(Map::new()));
    };
    let plain = keys.open_text(&sealed, &secret_aad(channel))?;
    let secrets: BTreeMap<String, String> =
        serde_json::from_str(&plain).map_err(|e| OneError::internal(e.to_string()))?;
    Ok(masked(&secrets))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test")]

    use ever_one_notify_api::{NotifyChannel, Payload, RenderCx, ResolvedConfig, Sent};
    use serde_json::{Value, json};

    use super::{mask, masked, split};

    struct Hook;

    #[async_trait::async_trait]
    impl NotifyChannel for Hook {
        fn kind(&self) -> &'static str {
            "hook"
        }
        fn config_schema(&self) -> Value {
            json!({ "type": "object" })
        }
        fn secret_fields(&self) -> &'static [&'static str] {
            &["url", "token"]
        }
        fn validate(&self, _config: &ResolvedConfig) -> Result<(), String> {
            Ok(())
        }
        fn render(&self, _notice: &ever_one_notify_api::Notice, _cx: &RenderCx) -> Payload {
            Payload {
                body: Value::Null,
                text: String::new(),
            }
        }
        fn render_digest(&self, _n: &[ever_one_notify_api::Notice], _cx: &RenderCx) -> Payload {
            Payload {
                body: Value::Null,
                text: String::new(),
            }
        }
        async fn send(
            &self,
            _payload: &Payload,
            _config: &ResolvedConfig,
            _key: &str,
        ) -> Result<Sent, ever_one_notify_api::NotifyError> {
            Ok(Sent {
                status: None,
                provider_ref: None,
            })
        }
    }

    #[test]
    fn secrets_leave_the_configuration() {
        let input = json!({
            "url": "https://hooks.example.test/T1/B2/planted-7f3a",
            "channel": "#deploys",
        });
        let split = split(&Hook, &input).unwrap();
        assert_eq!(split.config, json!({ "channel": "#deploys" }));
        assert_eq!(
            split.secrets["url"],
            "https://hooks.example.test/T1/B2/planted-7f3a"
        );
        assert!(!split.config.to_string().contains("planted"));
        assert!(super::split(&Hook, &json!({ "token": 5 })).is_err());
        assert!(super::split(&Hook, &json!("x")).is_err());
    }

    #[test]
    fn a_read_shows_only_the_last_four() {
        assert_eq!(mask("https://hooks.example.test/x/planted-7f3a"), "…7f3a");
        assert_eq!(mask("short-one"), "…");
        let shown = masked(&[("url".to_owned(), "abcdefghijklmnop".to_owned())].into());
        assert_eq!(shown, json!({ "url": "…mnop" }));
    }
}
