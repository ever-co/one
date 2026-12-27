//! `ever-one-oauth` — one generic OAuth 2.0 / OpenID Connect client.
//!
//! Every `login-*` plugin is this client plus a preset: endpoints, scopes and how to read the
//! person from the provider's profile endpoint. Authorization code flow with PKCE (S256) and a
//! single-use state, always.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod login;
pub mod oidc;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_identity_provider_api::{ExternalIdentity, IdentityProvider};
use ever_one_plugin_api::PluginManifest;
use serde::Deserialize;
use serde_json::Value;

/// How to turn the provider's profile into an [`ExternalIdentity`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Profile {
    /// GitHub: `GET /user` plus `GET /user/emails` for the verified primary address.
    GitHub {
        /// API base, `https://api.github.com` (overridable for GitHub Enterprise).
        api_base: String,
    },
    /// Standard OIDC userinfo (`sub`, `email`, `email_verified`, `name`, `picture`) — Google,
    /// LinkedIn, Rauthy, any OIDC issuer.
    OidcUserinfo {
        /// The userinfo endpoint.
        url: String,
    },
    /// Facebook Graph `me`.
    Facebook,
}

/// A configured OAuth/OIDC provider.
#[derive(Debug, Clone)]
pub struct OAuthProvider {
    id: String,
    label: String,
    client_id: String,
    client_secret: String,
    authorize_endpoint: String,
    token_endpoint: String,
    scopes: Vec<String>,
    profile: Profile,
    http: reqwest::Client,
}

/// Builder input.
#[derive(Debug, Clone)]
pub struct Config {
    /// Provider id.
    pub id: String,
    /// Button label.
    pub label: String,
    /// Client id.
    pub client_id: String,
    /// Client secret.
    pub client_secret: String,
    /// Authorization endpoint.
    pub authorize_endpoint: String,
    /// Token endpoint.
    pub token_endpoint: String,
    /// Scopes.
    pub scopes: Vec<String>,
    /// Profile mapping.
    pub profile: Profile,
}

/// A shared HTTP client: rustls, 15-second timeout, a product user agent.
///
/// # Errors
/// [`OneError::Internal`] if the TLS stack cannot initialise.
pub fn http_client() -> Result<reqwest::Client, OneError> {
    reqwest::Client::builder()
        .user_agent(concat!("ever-one/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(OneError::internal)
}

impl OAuthProvider {
    /// Builds a provider.
    ///
    /// # Errors
    /// [`OneError::Internal`] if the HTTP client cannot initialise.
    pub fn new(config: Config) -> Result<Self, OneError> {
        Ok(Self {
            id: config.id,
            label: config.label,
            client_id: config.client_id,
            client_secret: config.client_secret,
            authorize_endpoint: config.authorize_endpoint,
            token_endpoint: config.token_endpoint,
            scopes: config.scopes,
            profile: config.profile,
            http: http_client()?,
        })
    }

    /// The same provider, able to reach only `manifest`'s hosts and its own endpoints (authorize,
    /// token, profile) — rule R14. The discovered or configured endpoints are the operator's.
    ///
    /// # Errors
    /// [`OneError::Internal`] if the HTTP client cannot initialise.
    pub fn limited_to(mut self, manifest: &PluginManifest) -> Result<Self, OneError> {
        let mut endpoints = vec![self.authorize_endpoint.clone(), self.token_endpoint.clone()];
        match &self.profile {
            Profile::GitHub { api_base } => endpoints.push(api_base.clone()),
            Profile::OidcUserinfo { url } => endpoints.push(url.clone()),
            Profile::Facebook => {}
        }
        self.http = ever_one_outbound::builder(manifest, &endpoints)
            .user_agent(concat!("ever-one/", env!("CARGO_PKG_VERSION")))
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .map_err(OneError::internal)?;
        Ok(self)
    }

    /// An OIDC provider from its issuer's discovery document.
    ///
    /// # Errors
    /// [`OneError::Upstream`] if discovery fails.
    pub async fn discover(
        id: &str,
        label: &str,
        issuer: &str,
        client_id: &str,
        client_secret: &str,
    ) -> Result<Self, OneError> {
        #[derive(Deserialize)]
        #[allow(clippy::struct_field_names, reason = "the OIDC discovery wire names")]
        struct Discovery {
            authorization_endpoint: String,
            token_endpoint: String,
            userinfo_endpoint: String,
        }
        let http = http_client()?;
        let url = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
        let doc: Discovery = http
            .get(&url)
            .send()
            .await
            .map_err(|e| upstream(id, e))?
            .error_for_status()
            .map_err(|e| upstream(id, e))?
            .json()
            .await
            .map_err(|e| upstream(id, e))?;
        Ok(Self {
            id: id.to_owned(),
            label: label.to_owned(),
            client_id: client_id.to_owned(),
            client_secret: client_secret.to_owned(),
            authorize_endpoint: doc.authorization_endpoint,
            token_endpoint: doc.token_endpoint,
            scopes: vec!["openid".into(), "email".into(), "profile".into()],
            profile: Profile::OidcUserinfo {
                url: doc.userinfo_endpoint,
            },
            http,
        })
    }

    async fn access_token(
        &self,
        code: &str,
        verifier: &str,
        redirect_uri: &str,
    ) -> Result<String, OneError> {
        #[derive(Deserialize)]
        struct Grant {
            access_token: Option<String>,
            error: Option<String>,
            error_description: Option<String>,
        }
        let response = self
            .http
            .post(&self.token_endpoint)
            .header("accept", "application/json")
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect_uri),
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("code_verifier", verifier),
            ])
            .send()
            .await
            .map_err(|e| upstream(&self.id, e))?;
        let token: Grant = response.json().await.map_err(|e| upstream(&self.id, e))?;
        if let Some(error) = token.error {
            return Err(OneError::invalid(format!(
                "{}: {} {}",
                self.id,
                error,
                token.error_description.unwrap_or_default()
            )));
        }
        token
            .access_token
            .ok_or_else(|| OneError::invalid(format!("{}: no access token", self.id)))
    }

    async fn get_json(&self, url: &str, token: &str) -> Result<Value, OneError> {
        self.http
            .get(url)
            .bearer_auth(token)
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|e| upstream(&self.id, e))?
            .error_for_status()
            .map_err(|e| upstream(&self.id, e))?
            .json()
            .await
            .map_err(|e| upstream(&self.id, e))
    }
}

fn upstream(id: &str, error: impl std::fmt::Display) -> OneError {
    OneError::Upstream {
        service: id.to_owned(),
        message: error.to_string(),
    }
}

fn s(value: &Value, key: &str) -> Option<String> {
    match value.get(key)? {
        Value::String(v) if !v.is_empty() => Some(v.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Maps Facebook's `/me`. Facebook only returns confirmed addresses, by its documentation, but
/// nothing in the answer says so: the address neither starts an account nor joins one. The person
/// signs in by email link, then connects Facebook from settings (security walkthrough S3).
#[must_use]
pub fn from_facebook(provider: &str, me: Value) -> Option<ExternalIdentity> {
    Some(ExternalIdentity {
        provider: provider.to_owned(),
        subject: s(&me, "id")?,
        email: s(&me, "email").map(|e| e.to_lowercase()),
        email_verified: me.get("email").is_some(),
        email_claimed: false,
        name: s(&me, "name"),
        username: None,
        avatar_url: me
            .pointer("/picture/data/url")
            .and_then(Value::as_str)
            .map(str::to_owned),
        claims: me,
    })
}

/// Maps an OIDC userinfo document.
#[must_use]
pub fn from_oidc(provider: &str, info: &Value) -> Option<ExternalIdentity> {
    Some(ExternalIdentity {
        provider: provider.to_owned(),
        subject: s(info, "sub")?,
        email: s(info, "email").map(|e| e.to_lowercase()),
        email_verified: info
            .get("email_verified")
            .and_then(|v| v.as_bool().or_else(|| v.as_str().map(|s| s == "true")))
            .unwrap_or(false),
        // A stated `email_verified` claim.
        email_claimed: true,
        name: s(info, "name"),
        username: s(info, "preferred_username"),
        avatar_url: s(info, "picture"),
        claims: info.clone(),
    })
}

#[async_trait]
impl IdentityProvider for OAuthProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn authorize_url(&self, state: &str, pkce_challenge: &str, redirect_uri: &str) -> String {
        let Ok(mut url) = url::Url::parse(&self.authorize_endpoint) else {
            return self.authorize_endpoint.clone();
        };
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("scope", &self.scopes.join(" "))
            .append_pair("state", state)
            .append_pair("code_challenge", pkce_challenge)
            .append_pair("code_challenge_method", "S256");
        url.into()
    }

    async fn exchange(
        &self,
        code: &str,
        pkce_verifier: &str,
        redirect_uri: &str,
    ) -> Result<ExternalIdentity, OneError> {
        let token = self.access_token(code, pkce_verifier, redirect_uri).await?;
        match &self.profile {
            Profile::OidcUserinfo { url } => {
                let info = self.get_json(url, &token).await?;
                from_oidc(&self.id, &info).ok_or_else(|| {
                    OneError::invalid(format!("{}: userinfo has no subject", self.id))
                })
            }
            Profile::GitHub { api_base } => {
                let base = api_base.trim_end_matches('/');
                let user = self.get_json(&format!("{base}/user"), &token).await?;
                let emails = self
                    .get_json(&format!("{base}/user/emails"), &token)
                    .await
                    .unwrap_or(Value::Array(Vec::new()));
                let primary = emails.as_array().and_then(|list| {
                    list.iter().find(|e| {
                        e.get("primary").and_then(Value::as_bool) == Some(true)
                            && e.get("verified").and_then(Value::as_bool) == Some(true)
                    })
                });
                Ok(ExternalIdentity {
                    provider: self.id.clone(),
                    subject: s(&user, "id")
                        .ok_or_else(|| OneError::invalid("github: no user id"))?,
                    email: primary
                        .and_then(|e| s(e, "email"))
                        .map(|e| e.to_lowercase()),
                    email_verified: primary.is_some(),
                    // GitHub states `verified` on each address.
                    email_claimed: true,
                    name: s(&user, "name"),
                    username: s(&user, "login"),
                    avatar_url: s(&user, "avatar_url"),
                    claims: user,
                })
            }
            Profile::Facebook => {
                let me = self
                    .get_json(
                        "https://graph.facebook.com/me?fields=id,name,email,picture.type(large)",
                        &token,
                    )
                    .await?;
                from_facebook(&self.id, me).ok_or_else(|| OneError::invalid("facebook: no id"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_identity_provider_api::IdentityProvider;
    use serde_json::json;

    use super::{Config, OAuthProvider, Profile, from_oidc};

    #[test]
    fn the_authorize_url_carries_pkce_and_state() {
        let provider = OAuthProvider::new(Config {
            id: "google".into(),
            label: "Google".into(),
            client_id: "cid".into(),
            client_secret: "secret".into(),
            authorize_endpoint: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            token_endpoint: "https://oauth2.googleapis.com/token".into(),
            scopes: vec!["openid".into(), "email".into()],
            profile: Profile::OidcUserinfo {
                url: "https://openidconnect.googleapis.com/v1/userinfo".into(),
            },
        })
        .unwrap();
        let url = provider.authorize_url(
            "st",
            "ch",
            "https://one-app.ever.co/v1/auth/oauth/google/callback",
        );
        assert!(url.contains("code_challenge=ch"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("state=st"));
        assert!(url.contains("scope=openid+email"));
        assert!(
            !url.contains("secret"),
            "the client secret never goes to the browser"
        );
    }

    #[test]
    fn oidc_userinfo_maps_to_an_identity() {
        let id = from_oidc(
            "google",
            &json!({ "sub": "123", "email": "Ana@Example.com", "email_verified": true, "name": "Ana" }),
        )
        .unwrap();
        assert_eq!(id.subject, "123");
        assert_eq!(id.email.as_deref(), Some("ana@example.com"));
        assert!(id.email_verified);
        assert!(id.email_claimed, "a stated claim");
        assert!(
            from_oidc("google", &json!({ "email": "x@y.z" })).is_none(),
            "no subject"
        );
    }

    #[test]
    fn a_facebook_address_is_implied_not_claimed() {
        let id = super::from_facebook(
            "facebook",
            json!({ "id": "42", "email": "Ana@Example.com", "name": "Ana",
                    "picture": { "data": { "url": "https://x/p.jpg" } } }),
        )
        .unwrap();
        assert_eq!(id.email.as_deref(), Some("ana@example.com"));
        assert!(id.email_verified, "Facebook's documentation says so");
        assert!(!id.email_claimed, "but nothing in the answer does (S3)");
        assert_eq!(id.avatar_url.as_deref(), Some("https://x/p.jpg"));
        assert!(super::from_facebook("facebook", json!({ "email": "x@y.z" })).is_none());
    }
}
