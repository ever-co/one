//! The generic `login-*` plugin: a preset plus credentials becomes a registered
//! [`IdentityProvider`].
//!
//! Each provider ships as its own plugin crate (`login-github`, `login-google`, …) so it is its
//! own cargo feature and can be left out of a build; the crate is a manifest and a [`Preset`],
//! and this type does the rest.
//!
//! Credentials come from the plugin's configuration (`ONE_PLUGIN_CONFIG`), falling back to
//! `ONE_LOGIN_<ID>_CLIENT_ID` / `ONE_LOGIN_<ID>_CLIENT_SECRET` (`<ID>` = the provider id,
//! upper-cased, dashes as underscores). A provider without credentials starts **dormant**: the
//! plugin is active, no button appears, nothing fails — so one image serves every environment.
//!
//! `ONE_LOGIN_PROVIDERS` (read by the composition root, set on the [`IdentityProviders`]
//! registry) lists the providers to offer, in button order (`ever-id,rauthy`). Unset, every
//! configured provider is offered. A configured provider the list leaves out stays dormant too,
//! and says so once at start-up; the root warns about a listed id that nothing registered.
//!
//! Login plugins do not declare a `provides()` service: services are exclusive (one provider
//! each), while any number of sign-in providers register side by side into the
//! [`IdentityProviders`] registry.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use ever_one_identity_provider_api::IdentityProviders;
use ever_one_plugin_api::{
    Plugin, PluginContext, PluginError, PluginManifest, PluginResult, Registrar, Registration,
};
use serde::Deserialize;

use crate::{Config, OAuthProvider, Profile};

/// How a provider is built.
#[derive(Debug, Clone, Copy)]
pub enum Preset {
    /// Fixed endpoints.
    Static {
        /// Provider id (URL segment, session `auth_method`).
        id: &'static str,
        /// Button label.
        label: &'static str,
        /// Authorization endpoint.
        authorize: &'static str,
        /// Token endpoint.
        token: &'static str,
        /// Scopes.
        scopes: &'static [&'static str],
        /// Profile mapping.
        profile: StaticProfile,
    },
    /// OIDC discovery from an issuer (configurable; `default_issuer` when not set).
    Discover {
        /// Default provider id.
        id: &'static str,
        /// Default button label.
        label: &'static str,
        /// Default issuer.
        default_issuer: Option<&'static str>,
    },
}

/// The profile mapping of a static preset.
#[derive(Debug, Clone, Copy)]
pub enum StaticProfile {
    /// GitHub REST (`api_base` overridable for GitHub Enterprise).
    GitHub,
    /// OIDC userinfo at a fixed URL.
    Userinfo(&'static str),
    /// Facebook Graph.
    Facebook,
}

/// Operator configuration for a `login-*` plugin.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// OAuth client id.
    pub client_id: Option<String>,
    /// OAuth client secret.
    pub client_secret: Option<String>,
    /// Button label override.
    pub label: Option<String>,
    /// Provider id override (OIDC presets only; e.g. a second OIDC issuer).
    pub id: Option<String>,
    /// OIDC issuer override.
    pub issuer: Option<String>,
    /// GitHub Enterprise API base (`https://ghe.example.com/api/v3`).
    pub api_base: Option<String>,
    /// GitHub Enterprise web base (`https://ghe.example.com`).
    pub web_base: Option<String>,
}

/// A `login-*` plugin.
pub struct LoginPlugin {
    manifest: &'static PluginManifest,
    preset: Preset,
    provider: OnceLock<Option<Arc<OAuthProvider>>>,
}

impl LoginPlugin {
    /// A login plugin for `preset`, described by `manifest`.
    #[must_use]
    pub const fn new(manifest: &'static PluginManifest, preset: Preset) -> Self {
        Self {
            manifest,
            preset,
            provider: OnceLock::new(),
        }
    }

    /// The variables this plugin reads its credentials from (`ONE_LOGIN_<ID>_*`).
    #[must_use]
    pub fn env_names(&self) -> [String; 3] {
        ["CLIENT_ID", "CLIENT_SECRET", "ISSUER"].map(|field| self.env_key(field))
    }

    fn env_key(&self, field: &str) -> String {
        format!(
            "ONE_LOGIN_{}_{field}",
            self.provider_id().to_uppercase().replace('-', "_")
        )
    }

    /// The provider id this plugin registers (before configuration overrides).
    #[must_use]
    pub const fn provider_id(&self) -> &'static str {
        match self.preset {
            Preset::Static { id, .. } | Preset::Discover { id, .. } => id,
        }
    }

    /// Whether credentials were found and the provider is registered.
    #[must_use]
    pub fn is_configured(&self) -> bool {
        self.provider.get().is_some_and(Option::is_some)
    }

    /// The provider id this plugin registers under, configuration included (an OIDC preset's
    /// `id` override; a static preset's id is fixed).
    fn registered_id(&self, settings: &Settings) -> String {
        match self.preset {
            Preset::Static { id, .. } => id.to_owned(),
            Preset::Discover { id, .. } => settings.id.clone().unwrap_or_else(|| id.to_owned()),
        }
    }

    fn settings(&self, config: &serde_json::Value) -> PluginResult<Settings> {
        let mut settings: Settings = if config.is_null() {
            Settings::default()
        } else {
            serde_json::from_value(config.clone())
                .map_err(|e| PluginError::config(self.manifest.id, e))?
        };
        let env_key = |field: &str| self.env_key(field);
        if settings.client_id.is_none() {
            settings.client_id =
                ever_one_plugin_api::env::var(self.manifest, &env_key("CLIENT_ID")).ok();
        }
        if settings.client_secret.is_none() {
            settings.client_secret =
                ever_one_plugin_api::env::var(self.manifest, &env_key("CLIENT_SECRET")).ok();
        }
        if settings.issuer.is_none() {
            settings.issuer = ever_one_plugin_api::env::var(self.manifest, &env_key("ISSUER")).ok();
        }
        // A login provider id never looks like a team's own sign-in method (`sso:<config>`, spec
        // 011 D2): a workspace requirement names exactly one of the two.
        if settings.id.as_deref().is_some_and(|id| id.contains(':')) {
            return Err(PluginError::config(
                self.manifest.id,
                "a login provider id cannot contain `:`",
            ));
        }
        Ok(settings)
    }

    async fn build(&self, settings: Settings) -> PluginResult<Option<OAuthProvider>> {
        let (Some(client_id), Some(client_secret)) = (
            settings.client_id.filter(|v| !v.is_empty()),
            settings.client_secret.filter(|v| !v.is_empty()),
        ) else {
            return Ok(None);
        };
        let provider = match self.preset {
            Preset::Static {
                id,
                label,
                authorize,
                token,
                scopes,
                profile,
            } => {
                let web = settings
                    .web_base
                    .as_deref()
                    .map(|b| b.trim_end_matches('/'));
                let (authorize, token) = match web {
                    Some(web) => (
                        format!("{web}/login/oauth/authorize"),
                        format!("{web}/login/oauth/access_token"),
                    ),
                    None => (authorize.to_owned(), token.to_owned()),
                };
                OAuthProvider::new(Config {
                    id: id.to_owned(),
                    label: settings.label.unwrap_or_else(|| label.to_owned()),
                    client_id,
                    client_secret,
                    authorize_endpoint: authorize,
                    token_endpoint: token,
                    scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
                    profile: match profile {
                        StaticProfile::GitHub => Profile::GitHub {
                            api_base: settings
                                .api_base
                                .unwrap_or_else(|| "https://api.github.com".into()),
                        },
                        StaticProfile::Userinfo(url) => Profile::OidcUserinfo {
                            url: url.to_owned(),
                        },
                        StaticProfile::Facebook => Profile::Facebook,
                    },
                })
            }
            Preset::Discover {
                id,
                label,
                default_issuer,
            } => {
                let issuer = settings
                    .issuer
                    .or_else(|| default_issuer.map(str::to_owned))
                    .ok_or_else(|| PluginError::config(self.manifest.id, "`issuer` is required"))?;
                OAuthProvider::discover(
                    settings.id.as_deref().unwrap_or(id),
                    settings.label.as_deref().unwrap_or(label),
                    &issuer,
                    &client_id,
                    &client_secret,
                )
                .await
            }
        };
        provider
            .and_then(|p| p.limited_to(self.manifest))
            .map(Some)
            .map_err(|e| PluginError::init(self.manifest.id, e))
    }
}

/// Both halves of the client credentials, neither empty (what `LoginPlugin::build` needs).
fn has_credentials(settings: &Settings) -> bool {
    [&settings.client_id, &settings.client_secret]
        .into_iter()
        .all(|v| v.as_deref().is_some_and(|v| !v.is_empty()))
}

#[async_trait]
impl Plugin for LoginPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        self.manifest
    }

    fn configure(&self, config: &serde_json::Value) -> PluginResult<()> {
        self.settings(config).map(|_| ())
    }

    fn config_schema(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "client_id": { "type": "string" },
                "client_secret": { "type": "string", "writeOnly": true },
                "label": { "type": "string" },
                "id": { "type": "string" },
                "issuer": { "type": "string", "format": "uri" },
                "api_base": { "type": "string", "format": "uri" },
                "web_base": { "type": "string", "format": "uri" }
            }
        }))
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let settings = self.settings(cx.config())?;
        // Configured, but the operator's offer list (`ONE_LOGIN_PROVIDERS`) leaves it out: dormant,
        // and not even discovered.
        let id = self.registered_id(&settings);
        if has_credentials(&settings)
            && let Some(registry) = cx.resources().get::<IdentityProviders>()
            && !registry.offers(&id)
        {
            tracing::info!(
                plugin = self.manifest.id.as_str(),
                provider = %id,
                "sign-in provider `{id}` is configured, but ONE_LOGIN_PROVIDERS does not list it: \
                 dormant (no button)"
            );
            let _ = self.provider.set(None);
            return Ok(());
        }
        let provider = self.build(settings).await?.map(Arc::new);
        if let Some(provider) = &provider {
            let registry = cx
                .resources()
                .require::<IdentityProviders>(self.manifest.id)?;
            registry.register(provider.clone());
        }
        let _ = self.provider.set(provider);
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use ever_one_identity_provider_api::IdentityProviders;
    use ever_one_plugin_api::{Plugin, PluginContext, PluginId, PluginManifest, Resources};

    use super::{LoginPlugin, Preset, Settings, StaticProfile};

    static MANIFEST: PluginManifest = PluginManifest {
        id: PluginId::new("login-oidc"),
        name: "OIDC",
        version: "0.0.0",
        description: "",
        capabilities: &[],
        permissions: &[],
        outbound_hosts: &["*"],
        env: &[],
        storage: &[],
    };

    #[test]
    fn login_ids_cannot_look_like_sso_methods() {
        let plugin = LoginPlugin::new(
            &MANIFEST,
            Preset::Discover {
                id: "oidc",
                label: "OIDC",
                default_issuer: None,
            },
        );
        // Every field given, so nothing is read from the environment.
        let config = |id: &str| {
            serde_json::json!({ "id": id, "client_id": "a", "client_secret": "b",
                                "issuer": "https://idp.example.com" })
        };
        assert!(plugin.settings(&config("sso:x")).is_err());
        assert!(plugin.settings(&config("corp")).is_ok());
    }

    const DISCOVER: Preset = Preset::Discover {
        id: "ever-id",
        label: "Ever ID",
        // Never reached: a test that discovers fails.
        default_issuer: Some("https://idp.invalid"),
    };

    const STATIC: Preset = Preset::Static {
        id: "gh",
        label: "GH",
        authorize: "https://gh.example.com/authorize",
        token: "https://gh.example.com/token",
        scopes: &["openid"],
        profile: StaticProfile::Userinfo("https://gh.example.com/userinfo"),
    };

    /// Every field given, so nothing is read from the environment.
    fn credentials() -> serde_json::Value {
        serde_json::json!({ "client_id": "a", "client_secret": "b", "issuer": "https://idp.invalid" })
    }

    async fn start(plugin: &LoginPlugin, registry: &IdentityProviders, config: serde_json::Value) {
        let cx = PluginContext::with_resources(
            MANIFEST.id,
            config,
            Resources::new().with(registry.clone()),
        );
        plugin.init(&cx).await.unwrap();
    }

    #[test]
    fn the_registered_id_follows_an_oidc_override() {
        let discover = LoginPlugin::new(&MANIFEST, DISCOVER);
        let settings = |id: Option<&str>| Settings {
            id: id.map(str::to_owned),
            ..Settings::default()
        };
        assert_eq!(discover.registered_id(&settings(None)), "ever-id");
        assert_eq!(discover.registered_id(&settings(Some("corp"))), "corp");
        let fixed = LoginPlugin::new(&MANIFEST, STATIC);
        assert_eq!(fixed.registered_id(&settings(Some("corp"))), "gh");
    }

    #[tokio::test]
    async fn a_configured_provider_the_offer_list_leaves_out_stays_dormant() {
        let registry = IdentityProviders::new();
        registry.offer_only(vec!["rauthy".into()]);
        let plugin = LoginPlugin::new(&MANIFEST, DISCOVER);
        // Discovery of `idp.invalid` would fail the init: the provider is not even built.
        start(&plugin, &registry, credentials()).await;
        assert!(!plugin.is_configured());
        assert!(registry.list().is_empty(), "no button");
        assert!(registry.get("ever-id").is_none(), "no sign-in either");
        assert_eq!(registry.unregistered_offers(), ["rauthy"]);
    }

    #[tokio::test]
    async fn an_offered_provider_registers() {
        for offer in [None, Some(vec!["rauthy".to_owned(), "gh".to_owned()])] {
            let registry = IdentityProviders::new();
            if let Some(ids) = offer.clone() {
                registry.offer_only(ids);
            }
            let plugin = LoginPlugin::new(&MANIFEST, STATIC);
            start(&plugin, &registry, credentials()).await;
            assert!(plugin.is_configured(), "{offer:?}");
            assert_eq!(registry.list(), [("gh".to_owned(), "GH".to_owned())]);
        }
    }

    #[tokio::test]
    async fn a_listed_provider_without_credentials_is_dormant_and_reported() {
        let registry = IdentityProviders::new();
        registry.offer_only(vec!["gh".into()]);
        let plugin = LoginPlugin::new(&MANIFEST, STATIC);
        start(
            &plugin,
            &registry,
            serde_json::json!({ "client_id": "", "client_secret": "", "issuer": "https://x" }),
        )
        .await;
        assert!(!plugin.is_configured());
        assert_eq!(registry.unregistered_offers(), ["gh"]);
    }
}
