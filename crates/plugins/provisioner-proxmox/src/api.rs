//! The Proxmox VE API client of one target: `PVEAPIToken` auth, TLS pinned to the cluster certificate's
//! SHA-256 fingerprint (PS §3.6 `TLS_FINGERPRINT`; never the system roots, never "accept invalid"), the
//! PS §3.4 error mapping, retries of the retryable errors, and waiting on tasks.

use std::sync::Arc;
use std::time::Duration;

use ever_one_provisioner_api::ProvisionError;
use reqwest::Method;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

/// Retry policy (`provisioner-proxmox.retry`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Retry {
    /// Attempts per call, the first included.
    pub attempts: u32,
    /// The first backoff.
    pub base_ms: u64,
    /// The largest backoff.
    pub cap_ms: u64,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            attempts: 6,
            base_ms: 2000,
            cap_ms: 60_000,
        }
    }
}

/// Parses a SHA-256 fingerprint (`AB:CD:…` or plain hex, any case).
///
/// # Errors
/// [`ProvisionError::InvalidRequest`] unless it is 32 bytes of hex.
pub fn parse_fingerprint(text: &str) -> Result<[u8; 32], ProvisionError> {
    let hex: String = text
        .chars()
        .filter(|c| *c != ':' && !c.is_whitespace())
        .collect();
    let bad =
        || ProvisionError::InvalidRequest("tls_fingerprint must be a SHA-256 fingerprint".into());
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad());
    }
    let mut out = [0_u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).map_err(|_| bad())?;
    }
    Ok(out)
}

/// Trusts exactly one certificate: the one whose SHA-256 is the pin. Signatures are still verified.
#[derive(Debug)]
struct Pinned {
    sha256: [u8; 32],
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if Sha256::digest(end_entity.as_ref())[..] == self.sha256[..] {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "the Proxmox certificate does not match the pinned fingerprint".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// A rustls client config that trusts only the pinned certificate (`ring` named explicitly: the tree
/// carries two providers).
///
/// # Errors
/// [`ProvisionError::Internal`] if rustls refuses the protocol versions.
pub fn pinned_tls(sha256: [u8; 32]) -> Result<rustls::ClientConfig, ProvisionError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(
        rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| ProvisionError::Internal(format!("TLS: {e}")))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned { sha256, provider }))
            .with_no_client_auth(),
    )
}

/// The PS §3.4 mapping of a Proxmox answer.
#[must_use]
pub fn map_error(status: u16, message: &str, retry_after: Option<Duration>) -> ProvisionError {
    let m = message.to_owned();
    let lower = message.to_ascii_lowercase();
    if lower.contains("protection mode enabled") {
        return ProvisionError::protected("delete_protection", message);
    }
    if status == 404 || lower.contains("does not exist") || lower.contains("no such") {
        return ProvisionError::NotFound(m);
    }
    if lower.contains("is locked")
        || lower.contains("already running")
        || lower.contains("got timeout")
    {
        return ProvisionError::Conflict(m);
    }
    // A name or VMID clash is the caller's to resolve, never retried as an outage.
    if lower.contains("already exists") || lower.contains("already used") {
        return ProvisionError::InvalidRequest(m);
    }
    match status {
        401 | 403 => ProvisionError::Unauthorized,
        429 => ProvisionError::RateLimited {
            retry_after: retry_after.unwrap_or(Duration::from_secs(1)),
        },
        400 => ProvisionError::InvalidRequest(m),
        s if s >= 500 => ProvisionError::ProviderUnavailable(format!("{s}: {m}")),
        _ => ProvisionError::Internal(format!("{status}: {m}")),
    }
}

/// One target's API.
#[derive(Clone)]
pub struct Api {
    http: reqwest::Client,
    base: String,
    token: Option<(String, String)>,
    retry: Retry,
    /// How often tasks are polled.
    pub poll: Duration,
}

impl std::fmt::Debug for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Api")
            .field("base", &self.base)
            .field("token", &self.token.as_ref().map(|(id, _)| id))
            .finish_non_exhaustive()
    }
}

impl Api {
    /// A client for `base` (`https://<node>:8006/api2/json`).
    #[must_use]
    pub fn new(
        http: reqwest::Client,
        base: &str,
        token: Option<(String, String)>,
        retry: Retry,
        poll: Duration,
    ) -> Self {
        Self {
            http,
            base: base.trim_end_matches('/').to_owned(),
            token,
            retry,
            poll,
        }
    }

    /// One call, retried on the retryable errors; answers the body's `data`.
    ///
    /// # Errors
    /// The mapped [`ProvisionError`].
    pub async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, ProvisionError> {
        let Some((id, secret)) = &self.token else {
            tracing::warn!(
                "provisioner-proxmox: the target has no token (set the variables its config names)"
            );
            return Err(ProvisionError::Unauthorized);
        };
        let mut attempt = 0;
        loop {
            let mut auth =
                reqwest::header::HeaderValue::from_str(&format!("PVEAPIToken={id}={secret}"))
                    .map_err(|_| {
                        ProvisionError::InvalidRequest(
                            "the Proxmox token is not a valid header value".into(),
                        )
                    })?;
            auth.set_sensitive(true);
            let mut request = self
                .http
                .request(method.clone(), format!("{}{path}", self.base))
                .header(reqwest::header::AUTHORIZATION, auth);
            if let Some(body) = body {
                request = request.json(body);
            }
            let outcome = match request.send().await {
                Err(e) => {
                    // A certificate that does not match the pin is a security event, not an outage.
                    let pin_refused = format!("{e:?}").contains("pinned fingerprint");
                    let text = e.without_url().to_string();
                    if pin_refused {
                        tracing::error!(
                            "provisioner-proxmox: TLS certificate does not match the pin"
                        );
                        Err(ProvisionError::Unauthorized)
                    } else {
                        Err(ProvisionError::ProviderUnavailable(format!(
                            "unreachable: {text}"
                        )))
                    }
                }
                Ok(response) => {
                    let status = response.status().as_u16();
                    let retry_after = response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.parse().ok())
                        .map(Duration::from_secs);
                    // PVE puts its message in the HTTP reason phrase (not always in the body).
                    let reason = response
                        .extensions()
                        .get::<hyper::ext::ReasonPhrase>()
                        .and_then(|r| std::str::from_utf8(r.as_bytes()).ok())
                        .map_or_else(
                            || {
                                response
                                    .status()
                                    .canonical_reason()
                                    .unwrap_or_default()
                                    .to_owned()
                            },
                            str::to_owned,
                        );
                    let value = response.json::<Value>().await.unwrap_or(Value::Null);
                    if (200..300).contains(&status) {
                        Ok(value.get("data").cloned().unwrap_or(Value::Null))
                    } else {
                        let message = value["message"].as_str().map_or(reason, str::to_owned);
                        Err(map_error(status, &message, retry_after))
                    }
                }
            };
            match outcome {
                Err(e) if e.retryable() && attempt + 1 < self.retry.attempts => {
                    let mut wait = Duration::from_millis(
                        self.retry
                            .base_ms
                            .saturating_mul(1_u64 << attempt.min(20))
                            .min(self.retry.cap_ms),
                    );
                    if let ProvisionError::RateLimited { retry_after } = &e {
                        wait = wait
                            .max(*retry_after)
                            .min(Duration::from_millis(self.retry.cap_ms));
                    }
                    tokio::time::sleep(wait).await;
                    attempt += 1;
                }
                other => return other,
            }
        }
    }

    /// `GET`.
    ///
    /// # Errors
    /// As [`Api::call`].
    pub async fn get(&self, path: &str) -> Result<Value, ProvisionError> {
        self.call(Method::GET, path, None).await
    }

    /// `POST`.
    ///
    /// # Errors
    /// As [`Api::call`].
    pub async fn post(&self, path: &str, body: &Value) -> Result<Value, ProvisionError> {
        self.call(Method::POST, path, Some(body)).await
    }

    /// `PUT`.
    ///
    /// # Errors
    /// As [`Api::call`].
    pub async fn put(&self, path: &str, body: &Value) -> Result<Value, ProvisionError> {
        self.call(Method::PUT, path, Some(body)).await
    }

    /// Polls a task until it stops (PS §3.6 `wait`). `Ok(Err(exitstatus))` when it ended in an error.
    ///
    /// # Errors
    /// [`ProvisionError::Timeout`] past `timeout`.
    pub async fn wait_task(
        &self,
        upid: &str,
        timeout: Duration,
    ) -> Result<Result<(), String>, ProvisionError> {
        let node = upid.split(':').nth(1).unwrap_or_default();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let status = self
                .get(&format!(
                    "/nodes/{node}/tasks/{}/status",
                    crate::backend::encode(upid)
                ))
                .await?;
            if status["status"] == "stopped" {
                let exit = status["exitstatus"].as_str().unwrap_or_default();
                return Ok(if exit == "OK" {
                    Ok(())
                } else {
                    Err(exit.to_owned())
                });
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(ProvisionError::Timeout(format!("task {upid}")));
            }
            tokio::time::sleep(self.poll).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ever_one_provisioner_api::ProvisionError;

    use super::{map_error, parse_fingerprint};

    /// PS §3.4: the Proxmox column of the mapping table.
    #[test]
    fn proxmox_errors_map_to_the_ps_3_4_table() {
        assert!(matches!(
            map_error(404, "x", None),
            ProvisionError::NotFound(_)
        ));
        assert!(matches!(
            map_error(500, "Configuration file 'x' does not exist", None),
            ProvisionError::NotFound(_)
        ));
        assert!(matches!(
            map_error(500, "VM 7001 is locked (clone)", None),
            ProvisionError::Conflict(_)
        ));
        assert_eq!(
            map_error(429, "slow down", Some(Duration::from_secs(4))),
            ProvisionError::RateLimited {
                retry_after: Duration::from_secs(4)
            }
        );
        assert!(matches!(
            map_error(500, "internal", None),
            ProvisionError::ProviderUnavailable(_)
        ));
        assert!(matches!(
            map_error(595, "no route to host", None),
            ProvisionError::ProviderUnavailable(_)
        ));
        assert!(matches!(
            map_error(400, "parameter verification failed", None),
            ProvisionError::InvalidRequest(_)
        ));
        assert_eq!(map_error(401, "x", None), ProvisionError::Unauthorized);
        assert_eq!(
            map_error(403, "Permission check failed", None),
            ProvisionError::Unauthorized
        );
        assert_eq!(
            map_error(500, "can't remove VM - protection mode enabled", None).protected_reason(),
            Some("delete_protection")
        );
    }

    #[test]
    fn fingerprints_parse_in_both_spellings() {
        let colon = "AB:".repeat(31) + "CD";
        assert_eq!(parse_fingerprint(&colon).unwrap()[31], 0xCD);
        assert_eq!(parse_fingerprint(&"ab".repeat(32)).unwrap()[0], 0xAB);
        assert!(parse_fingerprint("AB:CD").is_err());
        assert!(parse_fingerprint(&"zz".repeat(32)).is_err());
    }
}
