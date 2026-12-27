//! `secrets-github` — secret values written to GitHub Actions environment secrets (spec 001 D5).
//!
//! **Write-only** (R80): GitHub never gives a value back, so this backend lists names and dates,
//! accepts writes and deletes, and refuses [`SecretsBackend::resolve`] with
//! `backend-unsupported`. Values are sealed for the repository environment's public key
//! (libsodium sealed box) before they leave the process, and written as the person through their
//! GitHub connection (spec 001 D15): no connection, `backend-token-unavailable`.
//!
//! Project secrets map to the project data repository's environment of the same name, which is
//! created on first write. Team-wide secrets have no GitHub equivalent with environments, and are
//! refused.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_core::OneError;
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use ever_one_project_registry_api::ProjectRef;
use ever_one_secrets_api::{
    SecretMeta, SecretTarget, SecretValue, SecretsBackend, SecretsBackends, SecretsError,
};
use ever_one_vcs_api::VcsProviders;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("secrets-github"),
    name: "GitHub secrets",
    version: "0.1.0",
    description: "Secret values written to GitHub Actions environment secrets (write-only).",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["api.github.com"],
    env: &[],
    storage: &[],
};

/// The backend.
pub struct GithubSecrets {
    http: reqwest::Client,
    api: String,
    vcs: VcsProviders,
}

fn upstream(message: impl std::fmt::Display) -> SecretsError {
    SecretsError::Other(OneError::Upstream {
        service: "github".into(),
        message: message.to_string(),
    })
}

/// Seals `value` for a libsodium public key (base64), as GitHub's secrets API requires.
fn seal_for(public_key_b64: &str, value: &[u8]) -> Result<String, SecretsError> {
    let raw = STANDARD.decode(public_key_b64).map_err(upstream)?;
    let bytes: [u8; 32] = raw
        .try_into()
        .map_err(|_| upstream("the repository public key is not 32 bytes"))?;
    let key = crypto_box::PublicKey::from(bytes);
    let sealed = key
        .seal(&mut crypto_box::aead::OsRng, value)
        .map_err(|_| upstream("sealing failed"))?;
    Ok(STANDARD.encode(sealed))
}

/// An environment name GitHub accepts in a URL path.
fn env_segment(env: &str) -> Result<&str, SecretsError> {
    if ever_one_secrets_api::valid_environment(env) {
        Ok(env)
    } else {
        Err(SecretsError::Other(OneError::invalid(
            "invalid environment",
        )))
    }
}

/// A secret name GitHub accepts (and that cannot alter the URL).
fn name_segment(name: &str) -> Result<&str, SecretsError> {
    if ever_one_secrets_api::valid_secret_name(name) && !name.starts_with("GITHUB_") {
        Ok(name)
    } else {
        Err(SecretsError::Other(OneError::invalid(
            "invalid secret name",
        )))
    }
}

impl GithubSecrets {
    fn project(target: &SecretTarget) -> Result<&ProjectRef, SecretsError> {
        let project = target.project.as_ref().ok_or_else(|| {
            SecretsError::Unsupported(
                "GitHub secrets are per project; team-wide secrets are not".into(),
            )
        })?;
        if project.provider != "github" {
            return Err(SecretsError::Unsupported(
                "this project's repository is not on GitHub".into(),
            ));
        }
        Ok(project)
    }

    async fn token(&self, target: &SecretTarget) -> Result<String, SecretsError> {
        let Some(vcs) = self.vcs.get("github") else {
            return Err(SecretsError::TokenUnavailable(
                "GitHub is not configured".into(),
            ));
        };
        let Some(actor) = target.actor else {
            return Err(SecretsError::TokenUnavailable(
                "GitHub secrets are written as a person".into(),
            ));
        };
        vcs.user_token(actor)
            .await?
            .ok_or_else(|| SecretsError::TokenUnavailable("connect GitHub first".into()))
    }

    async fn call(
        &self,
        token: &str,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Option<Value>, SecretsError> {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.api))
            .bearer_auth(token)
            .header("accept", "application/vnd.github+json")
            .header("x-github-api-version", "2022-11-28")
            .header("user-agent", "ever-one");
        if let Some(body) = body {
            req = req.json(&body);
        }
        let res = req.send().await.map_err(upstream)?;
        match res.status().as_u16() {
            404 => Ok(None),
            401 | 403 => Err(SecretsError::TokenUnavailable(
                "your GitHub connection cannot manage this repository's secrets".into(),
            )),
            s if (200..300).contains(&s) => {
                let text = res.text().await.map_err(upstream)?;
                if text.is_empty() {
                    Ok(Some(Value::Null))
                } else {
                    serde_json::from_str(&text).map(Some).map_err(upstream)
                }
            }
            s => Err(upstream(format!("status {s}"))),
        }
    }
}

#[async_trait]
impl SecretsBackend for GithubSecrets {
    fn id(&self) -> &'static str {
        ever_one_secrets_api::ids::GITHUB
    }

    fn readable(&self) -> bool {
        false
    }

    async fn list(
        &self,
        target: &SecretTarget,
        environment: Option<&str>,
    ) -> Result<Vec<SecretMeta>, SecretsError> {
        let project = Self::project(target)?;
        let token = self.token(target).await?;
        let repo = format!("/repos/{}/{}", project.owner, project.repo);
        let envs: Vec<String> = match environment {
            Some(e) => vec![env_segment(e)?.to_owned()],
            None => self
                .call(
                    &token,
                    reqwest::Method::GET,
                    &format!("{repo}/environments?per_page=100"),
                    None,
                )
                .await?
                .and_then(|v| {
                    v["environments"].as_array().map(|a| {
                        a.iter()
                            .filter_map(|e| e["name"].as_str().map(str::to_owned))
                            .collect()
                    })
                })
                .unwrap_or_default(),
        };
        let mut out = Vec::new();
        for env in envs {
            let Ok(env) = env_segment(&env).map(str::to_owned) else {
                continue;
            };
            let list = self
                .call(
                    &token,
                    reqwest::Method::GET,
                    &format!("{repo}/environments/{env}/secrets?per_page=100"),
                    None,
                )
                .await?
                .unwrap_or(Value::Null);
            for s in list["secrets"].as_array().into_iter().flatten() {
                let Some(name) = s["name"].as_str() else {
                    continue;
                };
                out.push(SecretMeta {
                    name: name.to_owned(),
                    environment: env.clone(),
                    readable: false,
                    updated_at: s["updated_at"]
                        .as_str()
                        .and_then(|t| OffsetDateTime::parse(t, &Rfc3339).ok()),
                });
            }
        }
        Ok(out)
    }

    async fn set(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<(), SecretsError> {
        let project = Self::project(target)?;
        let name = name_segment(name)?;
        let token = self.token(target).await?;
        let env = env_segment(environment)?;
        let repo = format!("/repos/{}/{}", project.owner, project.repo);
        // Creating an environment that exists is a no-op update.
        self.call(
            &token,
            reqwest::Method::PUT,
            &format!("{repo}/environments/{env}"),
            Some(json!({})),
        )
        .await?;
        let key = self
            .call(
                &token,
                reqwest::Method::GET,
                &format!("{repo}/environments/{env}/secrets/public-key"),
                None,
            )
            .await?
            .ok_or_else(|| upstream("no public key for that environment"))?;
        let (Some(key_id), Some(public)) = (key["key_id"].as_str(), key["key"].as_str()) else {
            return Err(upstream("malformed public key"));
        };
        let encrypted = seal_for(public, value.expose().as_bytes())?;
        self.call(
            &token,
            reqwest::Method::PUT,
            &format!("{repo}/environments/{env}/secrets/{name}"),
            Some(json!({"encrypted_value": encrypted, "key_id": key_id})),
        )
        .await?;
        Ok(())
    }

    async fn delete(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<bool, SecretsError> {
        let project = Self::project(target)?;
        let name = name_segment(name)?;
        let token = self.token(target).await?;
        let env = env_segment(environment)?;
        Ok(self
            .call(
                &token,
                reqwest::Method::DELETE,
                &format!(
                    "/repos/{}/{}/environments/{env}/secrets/{name}",
                    project.owner, project.repo
                ),
                None,
            )
            .await?
            .is_some())
    }

    async fn resolve(
        &self,
        _target: &SecretTarget,
        _environment: &str,
        _names: &[String],
    ) -> Result<BTreeMap<String, SecretValue>, SecretsError> {
        Err(SecretsError::Unsupported(
            "GitHub secrets are write-only; runs on GitHub read them there".into(),
        ))
    }
}

/// The plugin.
#[derive(Default)]
pub struct GithubSecretsPlugin;

impl GithubSecretsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for GithubSecretsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let api = cx
            .config()
            .get("api_base")
            .and_then(Value::as_str)
            .unwrap_or("https://api.github.com")
            .trim_end_matches('/')
            .to_owned();
        // R14: only the hosts the manifest declares, and the configured endpoint.
        let http = ever_one_outbound::builder(&MANIFEST, [&api])
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
        let r = cx.resources();
        r.require::<SecretsBackends>(MANIFEST.id)?
            .register(Arc::new(GithubSecrets {
                http,
                api,
                vcs: r.get::<VcsProviders>().unwrap_or_default(),
            }))
            .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    #[test]
    fn values_are_sealed_for_the_repository_key() {
        let secret = crypto_box::SecretKey::generate(&mut crypto_box::aead::OsRng);
        let public = STANDARD.encode(secret.public_key().as_bytes());
        let sealed = super::seal_for(&public, b"hunter2").unwrap();
        let opened = secret.unseal(&STANDARD.decode(sealed).unwrap()).unwrap();
        assert_eq!(opened, b"hunter2");
    }
}
