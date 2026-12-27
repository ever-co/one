//! A team email channel's own server or account (spec 038 / H17 §3.2 item 7). The
//! channel's configuration names it (`{"via": {"transport": "smtp", "from": "Ops <ops@…>"}}`)
//! and its credential is sealed with the channel's other secrets (`url` for `smtp`, `api_key`
//! for `resend`). A message carries only `notify:<channel id>`; the `mail` plugin asks this
//! plugin for the configuration when it sends, so a credential never rests in the mail queue,
//! and a channel changed or removed meanwhile takes effect for mail already queued.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{OneError, Sealing as _};
use ever_one_crypto::Sealer;
use ever_one_mail_api::{OverrideConfig, OverrideConfigs, TransportOverride};
use ever_one_notify_api::PrivateHosts;
use serde_json::Value;

use crate::deliver::secret_aad;
use crate::{PgPool, upstream};

/// The prefix of this plugin's configuration references: `notify:<channel id>`.
pub(crate) const PREFIX: &str = "notify:";

/// The fields of a team's own transport sealed with the channel's secrets: an SMTP URL holds its
/// password, an API key is one. The channel actions split them out with these.
pub const SECRET_FIELDS: [&str; 2] = ["url", "api_key"];

/// The team transport an email channel's configuration names, as its messages carry it.
pub(crate) fn of(channel: &str, config: &Value) -> Option<TransportOverride> {
    let transport = config.get("via")?.get("transport")?.as_str()?;
    Some(TransportOverride {
        transport: transport.to_owned(),
        config_ref: format!("{PREFIX}{channel}"),
    })
}

/// Resolves `notify:<channel id>` for the `mail` plugin.
pub(crate) struct Overrides {
    pub(crate) pool: PgPool,
    pub(crate) sealer: Arc<Sealer>,
    /// The operator's private ranges (`notifications.private_hosts`): a LAN mail server.
    pub(crate) hosts: PrivateHosts,
}

#[async_trait]
impl OverrideConfigs for Overrides {
    fn prefix(&self) -> &'static str {
        PREFIX
    }

    async fn resolve(&self, config_ref: &str) -> Result<OverrideConfig, OneError> {
        let channel = config_ref
            .strip_prefix(PREFIX)
            .ok_or_else(|| OneError::invalid(format!("`{config_ref}` is not a channel")))?;
        let row: Option<(Value, Option<String>, String)> = sqlx::query_as(
            "SELECT config, secret_sealed, state FROM p_notifications.channels
              WHERE id = $1 AND kind = 'email' AND account_id IS NULL",
        )
        .bind(channel)
        .fetch_optional(&self.pool)
        .await
        .map_err(upstream)?;
        let Some((config, sealed, state)) = row else {
            return Err(OneError::invalid("the email channel was removed"));
        };
        if state == "disabled" {
            return Err(OneError::invalid("the email channel is disabled"));
        }
        let Some(Value::Object(mut out)) = config.get("via").cloned() else {
            return Err(OneError::invalid(
                "the email channel sends through the installation's own mail now",
            ));
        };
        out.remove("transport");
        if let Some(sealed) = sealed {
            let plain = self.sealer.open_text(&sealed, &secret_aad(channel))?;
            let secrets: BTreeMap<String, String> =
                serde_json::from_str(&plain).map_err(|e| OneError::internal(e.to_string()))?;
            for field in SECRET_FIELDS {
                if let Some(value) = secrets.get(field) {
                    out.insert(field.to_owned(), Value::String(value.clone()));
                }
            }
        }
        Ok(OverrideConfig {
            config: Value::Object(out),
            private_ranges: self.hosts.get(),
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn a_channel_names_its_own_transport_by_reference() {
        let via = super::of(
            "nch_1",
            &json!({ "recipients": { "roles": ["owner"] },
                     "via": { "transport": "smtp", "from": "Ops <ops@shop.example>" } }),
        );
        assert_eq!(
            via.map(|v| (v.transport, v.config_ref)),
            Some(("smtp".to_owned(), "notify:nch_1".to_owned()))
        );
        assert!(
            super::of("nch_1", &json!({ "recipients": { "roles": ["owner"] } })).is_none(),
            "control: the installation's own mail"
        );
    }
}
