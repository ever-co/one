//! The plugin's settings (`ONE_PLUGIN_CONFIG["inference-gateway"]`; spec 014 decision 3, spec 017
//! §3).

use std::collections::BTreeMap;

use ever_one_platform_api::caller::valid_caller_name;
use ever_one_plugin_api::{PluginError, PluginResult};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;

use crate::MANIFEST;

/// The wire format a model provider speaks (spec 017 decision 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Wire {
    /// The Anthropic Messages API (`/v1/messages`).
    Anthropic,
    /// The `OpenAI` Chat Completions and Responses APIs.
    Openai,
}

/// One model provider's upstream.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelProvider {
    /// What it speaks.
    pub wire: Wire,
    /// `https://api.anthropic.com`; the request path (`/v1/messages`) is appended.
    pub base_url: String,
    /// The environment variable holding the provider key (never the key itself).
    #[serde(default)]
    pub key_env: Option<String>,
    /// Whether the upstream model name drops the `provider/` prefix (false for `OpenRouter`).
    #[serde(default = "yes")]
    pub strip_prefix: bool,
    /// Where the provider processes data (for a client's `allowed_regions`).
    #[serde(default)]
    pub regions: Vec<String>,
    /// Whether its terms allow training on API data (excluded by a client's `no_training`).
    #[serde(default)]
    pub trains_on_api_data: bool,
}

const fn yes() -> bool {
    true
}

/// One row of the price table (`llm_prices`, IG §5): what Ever One pays per million tokens.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceEntry {
    /// `provider/model`.
    pub model: String,
    /// USD per million input tokens.
    pub input_per_m: Decimal,
    /// USD per million output tokens.
    pub output_per_m: Decimal,
    /// USD per million cache-read tokens.
    #[serde(default)]
    pub cache_read_per_m: Decimal,
    /// USD per million cache-write tokens.
    #[serde(default)]
    pub cache_write_per_m: Decimal,
    /// `list` or `negotiated`.
    #[serde(default = "list")]
    pub price_source: String,
    /// When it applies from (default: the Unix epoch).
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub valid_from: Option<OffsetDateTime>,
}

fn list() -> String {
    "list".to_owned()
}

/// IG §4.1 layer 1: the installation's own narrowing (`null` = no restriction).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlatformLayer {
    /// Allowed model providers.
    #[serde(default)]
    pub allowed_model_providers: Option<Vec<String>>,
    /// Allowed models.
    #[serde(default)]
    pub allowed_models: Option<Vec<String>>,
}

/// Where minted tokens go (spec 017 decision 11).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum TokenSinkConfig {
    /// `OpenBao` KV v2: `<addr>/v1/<mount>/data/<instance>/llm`.
    Openbao {
        /// `https://bao.example:8200`.
        addr: String,
        /// The KV v2 mount (default `kv-instances`).
        #[serde(default = "kv_mount")]
        mount: String,
        /// The environment variable holding the gateway's write-only token.
        token_env: String,
    },
    /// In process memory (tests and the local stack; needs `allow_memory_sink`).
    Memory,
}

fn kv_mount() -> String {
    "kv-instances".to_owned()
}

/// The settings.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The callers Ever One staff registered for the Inference API; any other caller gets `403`.
    #[serde(default)]
    pub callers: Vec<String>,
    /// Model providers by id (`anthropic`, `openai`, `openrouter`, …).
    #[serde(default)]
    pub model_providers: BTreeMap<String, ModelProvider>,
    /// The price table.
    #[serde(default)]
    pub prices: Vec<PriceEntry>,
    /// Layer 1.
    #[serde(default)]
    pub platform: PlatformLayer,
    /// Where tokens go; without one, registration is refused.
    #[serde(default)]
    pub token_sink: Option<TokenSinkConfig>,
    /// Permits the `memory` sink (tests, the local stack).
    #[serde(default)]
    pub allow_memory_sink: bool,
    /// The Ever One global daily cap, USD (IG proxy-1; `null` = none).
    #[serde(default = "global_cap")]
    pub global_daily_cap_usd: Option<Decimal>,
    /// The environment variable holding the statement key (base64 of a 32-byte seed).
    #[serde(default = "statement_key_env")]
    pub statement_key_env: String,
    /// A token's life, seconds (26 h = 24 h + the 2 h overlap).
    #[serde(default = "token_ttl")]
    pub token_ttl_s: u64,
    /// The age at which a new token is minted, seconds (24 h).
    #[serde(default = "rotate_after")]
    pub rotate_after_s: u64,
    /// How often a stream re-checks the kill switches, milliseconds.
    #[serde(default = "kill_check")]
    pub kill_check_ms: u64,
    /// Calls one instance may have in flight in this process (IG §4.4 default 4).
    #[serde(default = "four")]
    pub max_concurrent_per_instance: usize,
    /// Ever One staff's global kill switch (decision 23): when set, every data-plane call is
    /// refused `503 killed {scope: global}` with this reason.
    #[serde(default)]
    pub global_kill: Option<String>,
}

const fn four() -> usize {
    4
}

#[allow(
    clippy::unnecessary_wraps,
    reason = "serde's default for an Option field"
)]
fn global_cap() -> Option<Decimal> {
    Some(Decimal::new(500, 0))
}

fn statement_key_env() -> String {
    "ONE_INFERENCE_STATEMENT_KEY".to_owned()
}

const fn token_ttl() -> u64 {
    26 * 3600
}

const fn rotate_after() -> u64 {
    24 * 3600
}

const fn kill_check() -> u64 {
    2000
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            callers: Vec::new(),
            model_providers: BTreeMap::new(),
            prices: Vec::new(),
            platform: PlatformLayer::default(),
            token_sink: None,
            allow_memory_sink: false,
            global_daily_cap_usd: global_cap(),
            statement_key_env: statement_key_env(),
            token_ttl_s: token_ttl(),
            rotate_after_s: rotate_after(),
            kill_check_ms: kill_check(),
            max_concurrent_per_instance: four(),
            global_kill: None,
        }
    }
}

fn provider_id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 32
        && id.starts_with(|c: char| c.is_ascii_lowercase())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

impl Settings {
    /// Parses and checks the settings (`null` = the defaults).
    ///
    /// # Errors
    /// [`PluginError::Config`] naming what is wrong.
    pub fn parse(config: &Value) -> PluginResult<Self> {
        let settings: Self = if config.is_null() {
            Self::default()
        } else {
            serde_json::from_value(config.clone())
                .map_err(|e| PluginError::config(MANIFEST.id, e))?
        };
        settings
            .check()
            .map_err(|e| PluginError::config(MANIFEST.id, e))?;
        Ok(settings)
    }

    fn check(&self) -> Result<(), String> {
        if let Some(bad) = self.callers.iter().find(|c| !valid_caller_name(c)) {
            return Err(format!("caller `{bad}` must match [a-z][a-z0-9-]{{0,31}}"));
        }
        for (id, p) in &self.model_providers {
            if !provider_id_ok(id) {
                return Err(format!(
                    "model provider `{id}` must match [a-z][a-z0-9-]{{0,31}}"
                ));
            }
            if !(p.base_url.starts_with("https://") || p.base_url.starts_with("http://")) {
                return Err(format!(
                    "model provider `{id}`: base_url must be an http(s) URL"
                ));
            }
        }
        for price in &self.prices {
            let Some((provider, model)) = price.model.split_once('/') else {
                return Err(format!(
                    "price `{}`: the model is `provider/model`",
                    price.model
                ));
            };
            if provider.is_empty() || model.is_empty() {
                return Err(format!(
                    "price `{}`: the model is `provider/model`",
                    price.model
                ));
            }
            if [
                price.input_per_m,
                price.output_per_m,
                price.cache_read_per_m,
                price.cache_write_per_m,
            ]
            .iter()
            .any(Decimal::is_sign_negative)
            {
                return Err(format!("price `{}`: negative", price.model));
            }
            if !matches!(price.price_source.as_str(), "list" | "negotiated") {
                return Err(format!(
                    "price `{}`: price_source is list or negotiated",
                    price.model
                ));
            }
        }
        if self.token_sink == Some(TokenSinkConfig::Memory) && !self.allow_memory_sink {
            return Err(
                "token_sink `memory` keeps tokens in process memory: set allow_memory_sink (tests and the local stack only)"
                    .to_owned(),
            );
        }
        if self
            .global_daily_cap_usd
            .is_some_and(|c| c.is_sign_negative())
        {
            return Err("global_daily_cap_usd cannot be negative".to_owned());
        }
        if self.rotate_after_s == 0 || self.token_ttl_s <= self.rotate_after_s {
            return Err("token_ttl_s must exceed rotate_after_s (the overlap)".to_owned());
        }
        if self.max_concurrent_per_instance == 0 {
            return Err("max_concurrent_per_instance must be at least 1".to_owned());
        }
        if self.kill_check_ms == 0 {
            return Err("kill_check_ms must be at least 1".to_owned());
        }
        Ok(())
    }

    /// The configured providers' base URLs (admitted by the outbound allow-list).
    #[must_use]
    pub fn endpoints(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .model_providers
            .values()
            .map(|p| p.base_url.clone())
            .collect();
        if let Some(TokenSinkConfig::Openbao { addr, .. }) = &self.token_sink {
            out.push(addr.clone());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Settings, TokenSinkConfig};

    #[test]
    fn settings_are_checked() {
        assert!(Settings::parse(&serde_json::Value::Null).is_ok());
        let ok = Settings::parse(&json!({
            "callers": ["ever-ops"],
            "model_providers": { "anthropic": { "wire": "anthropic", "base_url": "https://api.anthropic.com", "key_env": "ONE_ANTHROPIC_API_KEY" } },
            "prices": [{ "model": "anthropic/m", "input_per_m": "3", "output_per_m": "15" }],
            "token_sink": { "kind": "openbao", "addr": "https://bao:8200", "token_env": "BAO_TOKEN" }
        }))
        .expect("ok");
        assert_eq!(
            ok.token_sink,
            Some(TokenSinkConfig::Openbao {
                addr: "https://bao:8200".into(),
                mount: "kv-instances".into(),
                token_env: "BAO_TOKEN".into()
            })
        );
        assert_eq!(
            ok.global_daily_cap_usd,
            Some(rust_decimal::Decimal::new(500, 0))
        );
        for bad in [
            json!({ "callers": ["Ever Ops"] }),
            json!({ "nope": 1 }),
            json!({ "model_providers": { "Bad": { "wire": "openai", "base_url": "https://x" } } }),
            json!({ "model_providers": { "x": { "wire": "openai", "base_url": "ftp://x" } } }),
            json!({ "prices": [{ "model": "no-provider", "input_per_m": "1", "output_per_m": "1" }] }),
            json!({ "prices": [{ "model": "a/b", "input_per_m": "-1", "output_per_m": "1" }] }),
            json!({ "token_sink": { "kind": "memory" } }),
            json!({ "token_ttl_s": 10, "rotate_after_s": 10 }),
        ] {
            assert!(Settings::parse(&bad).is_err(), "{bad}");
        }
        assert!(
            Settings::parse(
                &json!({ "token_sink": { "kind": "memory" }, "allow_memory_sink": true })
            )
            .is_ok()
        );
        assert_eq!(
            Settings::parse(&json!({ "global_daily_cap_usd": null }))
                .expect("ok")
                .global_daily_cap_usd,
            None
        );
    }

    /// The deployment example stays a valid configuration.
    #[test]
    fn the_example_configuration_parses() {
        let example: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../deploy/inference-gateway/config.example.json"
        ))
        .expect("json");
        let settings = Settings::parse(&example).expect("valid");
        assert_eq!(settings.model_providers.len(), 3);
        assert!(!settings.model_providers["openrouter"].strip_prefix);
    }
}
