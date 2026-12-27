//! Certificate renewal and rotation (IA §3.4): a new key and CSR at ⅔ of the certificate's life
//! (`identity.renew_at_fraction`), `POST /v1/instance/cert/renew` over mTLS with the current
//! certificate, the files replaced atomically (0600), the HTTP clients rebuilt; `instance.command
//! rotate` does the same at once with the controller's one-shot nonce. The link picks the new
//! certificate up at its next connection.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use ever_one_instance_proto::paths;
use ever_one_instance_proto::routes::{CertRenewRequest, CertRenewResponse};
use time::OffsetDateTime;
use tokio::sync::{mpsc, watch};

use crate::identity::{IdentityFiles, MtlsClient, cert_info, key_and_csr, write_private};

/// What renewal needs.
#[derive(Debug, Clone)]
pub struct Renewal {
    /// The identity files.
    pub files: IdentityFiles,
    /// The instance.
    pub instance_id: String,
    /// The Runtime API base.
    pub api_url: String,
    /// When to renew (fraction of the lifetime).
    pub fraction: f64,
    /// Extra trust (tests, private CAs).
    pub extra: Option<PathBuf>,
}

impl Renewal {
    /// Renews once (`nonce`: a forced rotation).
    ///
    /// # Errors
    /// The controller refused, or the files cannot be written.
    pub async fn renew(
        &self,
        client: &MtlsClient,
        nonce: Option<String>,
    ) -> anyhow::Result<String> {
        let current = cert_info(&std::fs::read_to_string(&self.files.cert).context("cert.pem")?)?;
        let (key, csr) = key_and_csr(&self.instance_id)?;
        let response = client
            .get()
            .post(format!(
                "{}{}",
                self.api_url.trim_end_matches('/'),
                paths::CERT_RENEW
            ))
            .json(&CertRenewRequest {
                csr,
                current_serial: current.serial.clone(),
                rotate_nonce: nonce,
            })
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("cert renew: {}", e.without_url()))?;
        ensure!(
            response.status().is_success(),
            "cert renew: HTTP {}",
            response.status()
        );
        let body: CertRenewResponse = response.json().await.context("cert renew body")?;
        let fresh = cert_info(&body.client_cert)?;
        ensure!(
            fresh.instance_id.as_deref() == Some(self.instance_id.as_str()),
            "cert renew: the certificate names another instance"
        );
        ensure!(
            crate::identity::cert_matches_key(&body.client_cert, key.public_key_raw()),
            "cert renew: the certificate is not for the key just generated"
        );
        // Written beside, then swapped; a crash between the renames is finished at the next
        // start (`identity::finish_swap`).
        let new = |p: &std::path::Path| p.with_extension("pem.new");
        write_private(&new(&self.files.key), key.serialize_pem().as_bytes()).context("key.pem")?;
        write_private(&new(&self.files.cert), body.client_cert.as_bytes()).context("cert.pem")?;
        write_private(&new(&self.files.ca), body.ca_chain.as_bytes()).context("ca.pem")?;
        crate::identity::finish_swap(&self.files)?;
        client.rebuild()?;
        tracing::info!(serial = %fresh.serial, not_after = %fresh.not_after, "identity renewed");
        Ok(fresh.serial)
    }
}

/// What the renewal loop reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenewEvent {
    /// Renewed.
    Renewed {
        /// The new serial.
        serial: String,
    },
    /// Failing with less than 24 h left (`cert.expiring`).
    Expiring {
        /// Hours left.
        hours_left: i64,
    },
}

/// Renews at the fraction, or at once on `rotate`, until `shutdown`.
pub async fn renew_loop(
    renewal: Renewal,
    client: Arc<MtlsClient>,
    mut rotate: mpsc::Receiver<Option<String>>,
    events: mpsc::Sender<RenewEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut retry = Duration::from_secs(60);
    loop {
        let wait = match std::fs::read_to_string(&renewal.files.cert)
            .ok()
            .and_then(|pem| cert_info(&pem).ok())
        {
            Some(info) => {
                let at = info.renew_at(renewal.fraction);
                let now = OffsetDateTime::now_utc();
                if at > now {
                    Duration::try_from(at - now).unwrap_or(Duration::from_secs(60))
                } else {
                    Duration::ZERO
                }
            }
            None => Duration::from_secs(300),
        };
        let nonce = tokio::select! {
            () = tokio::time::sleep(wait) => None,
            n = rotate.recv() => match n {
                Some(n) => n.or_else(|| Some(String::new())),
                None => return,
            },
            _ = shutdown.changed() => return,
        };
        let nonce = nonce.filter(|n| !n.is_empty());
        match renewal.renew(&client, nonce).await {
            Ok(serial) => {
                retry = Duration::from_secs(60);
                let _ = events.send(RenewEvent::Renewed { serial }).await;
            }
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "identity renewal failed");
                if let Some(info) = std::fs::read_to_string(&renewal.files.cert)
                    .ok()
                    .and_then(|pem| cert_info(&pem).ok())
                {
                    let left = (info.not_after - OffsetDateTime::now_utc()).whole_hours();
                    if left < 24 {
                        let _ = events.send(RenewEvent::Expiring { hours_left: left }).await;
                    }
                }
                tokio::select! {
                    () = tokio::time::sleep(retry) => {}
                    _ = shutdown.changed() => return,
                }
                retry = (retry * 2).min(Duration::from_mins(30));
            }
        }
    }
}
