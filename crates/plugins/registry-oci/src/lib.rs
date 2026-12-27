//! `registry-oci` — a workspace's own image registries (spec 032 / H11 decision 28): any registry
//! that speaks the OCI distribution API, reached with the registry's own credential.
//!
//! - **The provider** of kind `oci` in the [`ImageRegistries`] slot opens a workspace's registry
//!   row as a [`Distribution`](ever_one_oci::Distribution). It serves every external flavour
//!   ([`FLAVOURS`]).
//! - **Grants:** for generic, Docker Hub, GitHub, GitLab, Quay and Harbor, the row's credential (a
//!   user name and a password or access token), sealed in the row and opened just in time, for
//!   the scopes asked; without a credential, anonymous (public images). For ECR, Artifact Registry
//!   and Azure Container Registry, a short-lived credential minted per grant from the row's
//!   (`cloud`: an ECR registry password, a Google access token, a token of the registry's own token
//!   service).
//! - **What each flavour can do** ([`capabilities`]): tag listing everywhere; deleting where the
//!   registry API allows it (not Docker Hub's, GitHub's or ECR's); signatures always under the
//!   fallback tag (no flavour is counted on for the referrers API); the cloud flavours' grants
//!   expire on the registry's side.
//! - **Where One reaches it:** `https://<its host>` (Docker Hub at its API host), plain HTTP only
//!   for a registry on this machine. The HTTP client reaches only public addresses, as do the
//!   registry's token service and its blobs' redirects (each hop checked), unless the operator
//!   sets `allow_private` (an on-premises installation whose registries are on its own network).
//!   The row's CA bundle is trusted besides the usual authorities. Minting goes through the same
//!   client: ECR's API in the registry's region, Google's token address, the registry's own token
//!   service.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

mod cloud;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_image_registry_api::reference::{api_host, on_this_machine};
use ever_one_image_registry_api::{
    Capabilities, Credential, Flavour, GrantSecret, ImageRegistries, ImageRegistry, RegistryConfig,
    RegistryError, RegistryGrant, RegistryProvider, RepoScope,
};
use ever_one_oci::{Client, Distribution, Grants, UrlCheck};
use ever_one_plugin_api::{
    Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult, Registrar,
    Registration,
};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("registry-oci"),
    name: "External image registries",
    version: "0.1.0",
    description: "A workspace's own image registries: any OCI distribution registry, reached with its own credential.",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

/// The provider kind a workspace's registry row names.
pub const KIND: &str = "oci";

/// The flavours this provider serves: every external one.
pub const FLAVOURS: [Flavour; 9] = [
    Flavour::Generic,
    Flavour::Dockerhub,
    Flavour::Ghcr,
    Flavour::Gitlab,
    Flavour::Quay,
    Flavour::Harbor,
    Flavour::Ecr,
    Flavour::Gar,
    Flavour::Acr,
];

/// How long a call to a registry may take.
const TIMEOUT: Duration = Duration::from_secs(120);

/// What a registry of `flavour` can do; `None` for a flavour this provider does not serve.
#[must_use]
pub fn capabilities(flavour: Flavour) -> Option<Capabilities> {
    let delete = match flavour {
        Flavour::Generic
        | Flavour::Gitlab
        | Flavour::Quay
        | Flavour::Harbor
        | Flavour::Gar
        | Flavour::Acr => true,
        // Docker Hub, GitHub and ECR delete images through their own APIs, not the registry's.
        Flavour::Dockerhub | Flavour::Ghcr | Flavour::Ecr => false,
        Flavour::Builtin => return None,
    };
    Some(Capabilities {
        delete,
        referrers: false,
        token_auth: matches!(flavour, Flavour::Ecr | Flavour::Gar | Flavour::Acr),
        webhooks: false,
        tag_listing: true,
        // Only `acr` mints a token for exactly the grant's repositories (`cloud::Acr`). The
        // others hand out the row's standing credential (`Standing`), an account-wide password
        // (`ecr`) or a service account's token (`gar`).
        scoped_grants: flavour == Flavour::Acr,
    })
}

/// The plugin's configuration.
#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// Reach registries on private addresses (an on-premises installation); default false.
    #[serde(default)]
    allow_private: bool,
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

/// A registry's standing credential as its grants: the same user name and password for any
/// scopes (the registry checks them; One uses a grant only within its scopes), or anonymous.
struct Standing {
    registry: String,
    credential: Option<Credential>,
}

#[async_trait]
impl Grants for Standing {
    async fn grant(
        &self,
        scopes: &[RepoScope],
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError> {
        let expires_at = OffsetDateTime::now_utc() + ttl;
        Ok(match &self.credential {
            Some(credential) => RegistryGrant {
                registry: self.registry.clone(),
                username: credential.username.clone(),
                secret: GrantSecret::Password(credential.secret.clone()),
                scopes: scopes.to_vec(),
                expires_at,
            },
            None => RegistryGrant::anonymous(self.registry.clone(), scopes.to_vec(), expires_at),
        })
    }
}

/// The `oci` provider.
struct Oci {
    allow_private: bool,
    /// Where ECR's API is, instead of the registry's region's (tests).
    ecr_api: Option<String>,
    /// Google's token address, instead of [`cloud::GOOGLE_TOKEN_URL`] (tests).
    google_token: Option<String>,
}

impl Oci {
    /// How `config`'s grants are minted, its registry reached with `http` at `base`.
    fn grants(
        &self,
        config: &RegistryConfig,
        http: &reqwest::Client,
        base: String,
    ) -> Result<Arc<dyn Grants>, RegistryError> {
        let flavour = config.flavour;
        let registry = config.endpoint.clone();
        if !matches!(flavour, Flavour::Ecr | Flavour::Gar | Flavour::Acr) {
            return Ok(Arc::new(Standing {
                registry,
                credential: config.credential.clone(),
            }));
        }
        let credential = config.credential.clone().ok_or_else(|| {
            RegistryError::Invalid(format!(
                "a `{}` registry needs its credential",
                flavour.as_str()
            ))
        })?;
        let http = http.clone();
        Ok(match flavour {
            Flavour::Ecr => {
                let (region, api) = cloud::ecr_api(&config.endpoint).ok_or_else(|| {
                    RegistryError::Invalid(
                        "an `ecr` registry's host is <account>.dkr.ecr.<region>.amazonaws.com"
                            .into(),
                    )
                })?;
                Arc::new(cloud::Ecr {
                    http,
                    registry,
                    region,
                    api: self.ecr_api.clone().unwrap_or(api),
                    credential,
                })
            }
            Flavour::Gar => Arc::new(cloud::Gar {
                http,
                registry,
                token_url: self
                    .google_token
                    .clone()
                    .unwrap_or_else(|| cloud::GOOGLE_TOKEN_URL.to_owned()),
                key: cloud::AccountKey::from_credential(&credential)?,
            }),
            _ => Arc::new(cloud::Acr {
                http,
                registry,
                base,
                credential,
            }),
        })
    }

    /// Whether One may fetch `url` (a registry's own address, or one it hands over).
    fn check(allow_private: bool) -> UrlCheck {
        UrlCheck::new(move |url| {
            ever_one_outbound::public::check_url(url, allow_private, allow_private)
                .map(drop)
                .map_err(|e| e.to_string())
        })
    }
}

impl RegistryProvider for Oci {
    fn kind(&self) -> &str {
        KIND
    }

    fn label(&self) -> &'static str {
        "External registry"
    }

    fn flavours(&self) -> &[Flavour] {
        &FLAVOURS
    }

    fn open(&self, config: &RegistryConfig) -> Result<Arc<dyn ImageRegistry>, RegistryError> {
        let capabilities = capabilities(config.flavour).ok_or_else(|| {
            RegistryError::Unsupported(format!(
                "the `{KIND}` provider does not serve `{}` registries",
                config.flavour.as_str()
            ))
        })?;
        let scheme = if on_this_machine(&config.endpoint) {
            "http"
        } else {
            "https"
        };
        let url = format!("{scheme}://{}/v2/", api_host(&config.endpoint));
        ever_one_outbound::public::check_url(&url, self.allow_private, self.allow_private)
            .map_err(|why| RegistryError::Invalid(format!("the registry's address: {why}")))?;
        let check = Self::check(self.allow_private);
        let mut builder = ever_one_outbound::public::builder(self.allow_private, TIMEOUT);
        if let Some(pem) = &config.ca_bundle {
            let certificates = reqwest::Certificate::from_pem_bundle(pem.as_bytes())
                .map_err(|e| RegistryError::Invalid(format!("the CA bundle: {e}")))?;
            for certificate in certificates {
                builder = builder.add_root_certificate(certificate);
            }
        }
        let http = builder
            .build()
            .map_err(|e| RegistryError::Failed(format!("the registry's HTTP client: {e}")))?;
        let grants = self.grants(
            config,
            &http,
            format!("{scheme}://{}", api_host(&config.endpoint)),
        )?;
        let registry = Distribution::new(
            Client::new(http.clone(), &config.endpoint).with_check(check.clone()),
            capabilities,
            config.ca_bundle.clone(),
            grants,
        )
        .with_upstream(http, check);
        Ok(Arc::new(registry))
    }
}

/// The `oci` provider; `allow_private` lets it reach registries on private addresses.
#[must_use]
pub fn provider(allow_private: bool) -> Arc<dyn RegistryProvider> {
    Arc::new(Oci {
        allow_private,
        ecr_api: None,
        google_token: None,
    })
}

/// The plugin: registers the `oci` provider into the [`ImageRegistries`] slot.
#[derive(Debug, Default)]
pub struct RegistryOciPlugin;

impl RegistryOciPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for RegistryOciPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    fn config_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "allow_private": { "type": "boolean", "description": "Let workspaces' registries be on private addresses (an on-premises installation); default false." }
            },
            "additionalProperties": false
        }))
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let settings = settings(cx.config())?;
        if settings.allow_private {
            tracing::warn!(
                "registry-oci may reach registries on private addresses (allow_private)"
            );
        }
        cx.resources()
            .require::<ImageRegistries>(MANIFEST.id)?
            .register(provider(settings.allow_private));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ever_one_image_registry_api::{
        Credential, Flavour, GrantSecret, RegistryConfig, RegistryError, RepoScope,
    };
    use ever_one_oci::Grants as _;
    use serde_json::json;

    use super::{FLAVOURS, Standing, capabilities, provider, settings};

    fn config(flavour: Flavour, endpoint: &str) -> RegistryConfig {
        RegistryConfig {
            id: "reg_1".into(),
            workspace: None,
            provider: "oci".into(),
            flavour,
            endpoint: endpoint.into(),
            namespace: None,
            credential: None,
            ca_bundle: None,
        }
    }

    #[test]
    fn each_served_flavour_lists_tags_and_signs_under_the_fallback_tag() {
        for flavour in FLAVOURS {
            let c = capabilities(flavour).unwrap();
            assert!(c.tag_listing && !c.referrers && !c.webhooks, "{flavour:?}");
            assert_eq!(
                c.delete,
                !matches!(flavour, Flavour::Dockerhub | Flavour::Ghcr | Flavour::Ecr),
                "{flavour:?}"
            );
            assert_eq!(
                c.token_auth,
                matches!(flavour, Flavour::Ecr | Flavour::Gar | Flavour::Acr),
                "{flavour:?}: the cloud flavours' grants expire"
            );
            assert_eq!(
                c.scoped_grants,
                flavour == Flavour::Acr,
                "{flavour:?}: only acr mints a token for exactly the grant's repositories"
            );
        }
        assert_eq!(FLAVOURS.len(), Flavour::ALL.len() - 1);
        assert!(capabilities(Flavour::Builtin).is_none());
    }

    #[test]
    fn a_registry_is_opened_only_where_it_may_be_reached() {
        let public = provider(false);
        assert_eq!(public.kind(), "oci");
        let hub = public
            .open(&config(Flavour::Dockerhub, "docker.io"))
            .unwrap();
        assert_eq!(hub.endpoint(), "docker.io");
        assert!(!hub.capabilities().delete);
        let refused = |r: Result<_, RegistryError>| match r {
            Err(e) => e.to_string(),
            Ok(_) => panic!("opened"),
        };
        assert!(
            refused(public.open(&config(Flavour::Builtin, "registry.example.com")))
                .contains("does not serve `builtin`")
        );
        let ecr = "123456789012.dkr.ecr.eu-west-1.amazonaws.com";
        assert!(refused(public.open(&config(Flavour::Ecr, ecr))).contains("needs its credential"));
        let with = |flavour, endpoint: &str, username: &str, secret: &str| {
            let mut c = config(flavour, endpoint);
            c.credential = Some(Credential {
                username: username.into(),
                secret: secret.into(),
            });
            c
        };
        let opened = public
            .open(&with(Flavour::Ecr, ecr, "AKIAEXAMPLE", "secret"))
            .unwrap();
        assert!(opened.capabilities().token_auth && !opened.capabilities().delete);
        assert!(
            refused(public.open(&with(Flavour::Ecr, "ecr.example.com", "AKIAEXAMPLE", "s")))
                .contains("<account>.dkr.ecr.<region>.amazonaws.com")
        );
        assert!(
            refused(public.open(&with(Flavour::Gar, "europe-docker.pkg.dev", "robot", "{}")))
                .contains("`_json_key`")
        );
        assert!(
            refused(public.open(&with(
                Flavour::Gar,
                "europe-docker.pkg.dev",
                "_json_key",
                "not json"
            )))
            .contains("service account's key file")
        );
        assert!(
            public
                .open(&with(Flavour::Acr, "acme.azurecr.io", "app-id", "secret"))
                .is_ok()
        );
        for private in [
            "10.0.0.4:5000",
            "169.254.169.254",
            "localhost:5000",
            "127.0.0.1:5000",
        ] {
            let why = refused(public.open(&config(Flavour::Generic, private)));
            assert!(why.contains("the registry's address"), "{private}: {why}");
        }
        let on_premises = provider(true);
        for private in ["10.0.0.4:5000", "localhost:5000"] {
            assert!(
                on_premises.open(&config(Flavour::Generic, private)).is_ok(),
                "{private}"
            );
        }
    }

    #[test]
    fn a_user_name_in_front_of_a_local_host_is_refused_for_itself() {
        // Even where private addresses may be reached, the host after the `@` is the registry: it
        // is not taken for this machine (so not plain HTTP), and the address is refused for the
        // credentials written in it.
        let on_premises = provider(true);
        for endpoint in [
            "localhost:5000@evil.example.com",
            "127.0.0.1:5000@10.0.0.4:5000",
            "[::1]:5000@evil.example.com",
        ] {
            let why = match on_premises.open(&config(Flavour::Generic, endpoint)) {
                Err(e) => e.to_string(),
                Ok(_) => panic!("{endpoint}: opened"),
            };
            assert!(
                why.contains("credentials do not belong in the URL"),
                "{endpoint}: {why}"
            );
        }
    }

    #[tokio::test]
    async fn grants_are_the_standing_credential_or_anonymous() {
        let scopes = [RepoScope::push("acme/web")];
        let with = Standing {
            registry: "ghcr.io".into(),
            credential: Some(Credential {
                username: "acme-bot".into(),
                secret: "ghp_token".into(),
            }),
        };
        let grant = with.grant(&scopes, Duration::from_secs(60)).await.unwrap();
        assert_eq!(grant.registry, "ghcr.io");
        assert_eq!(grant.username, "acme-bot");
        assert_eq!(grant.secret, GrantSecret::Password("ghp_token".into()));
        assert_eq!(grant.scopes, scopes);
        assert!(!grant.is_anonymous());
        let without = Standing {
            registry: "docker.io".into(),
            credential: None,
        };
        let anonymous = without
            .grant(&scopes, Duration::from_secs(60))
            .await
            .unwrap();
        assert!(anonymous.is_anonymous());
        assert_eq!(anonymous.scopes, scopes);
    }

    #[test]
    fn settings_take_allow_private_only() {
        assert!(!settings(&serde_json::Value::Null).unwrap().allow_private);
        assert!(
            settings(&json!({ "allow_private": true }))
                .unwrap()
                .allow_private
        );
        assert!(settings(&json!({ "allow_privat": true })).is_err());
    }
}
