//! Node identity, One's side (spec 025 / H04 decisions 8, 8a, 14; Q-H04-2: a CA of its own, the
//! Instance CA's issuance code).
//!
//! - **The node CA and One's command key**: one row per installation in `p_compute.node_ca`,
//!   made on first use.
//! - **`POST /v1/compute/agent/certificate`**: the agent's CSR, with its server token, becomes a
//!   30-day certificate; the answer pins One's command key on the node.
//! - **[`check_hello`]**: at every link admission a revoked node is refused; a node that holds a
//!   certificate must present it with a fresh proof of its key, and the certificate must chain
//!   to this installation's CA, name this installation and this server, and be the current one.
//! - **[`PgSigner`]**: every command One sends is signed with the command key.
//! - **`compute.servers.revoke`**: a revoked node's open link is closed and it can never link or
//!   get a certificate again.
//!
//! One row per installation in `p_compute.node_ca`, made on first use: a self-signed ECDSA P-256
//! CA (ten years) that signs 30-day node certificates whose URI SAN names this installation and
//! the server, and an Ed25519 key that signs every command sent to a node. Both private keys are
//! sealed (`sealed_columns`).

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_core::OneError;
use rand::RngCore as _;
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DistinguishedName,
    DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, SanType, SerialNumber,
};
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use sqlx::Row as _;
use time::OffsetDateTime;

use crate::{Deps, pg};

const ID: &str = "node-ca";
const AAD_CA: &str = "compute:node-ca:node-ca:key";
const AAD_SIGN: &str = "compute:node-ca:node-ca:sign";

/// The installation's node CA and command key, opened.
pub(crate) struct NodeCa {
    issuer: Issuer<'static, KeyPair>,
    /// The CA certificate (PEM): what a node certificate chains to.
    pub(crate) ca_pem: String,
    sign: Ed25519KeyPair,
    /// The installation named in every node SAN.
    pub(crate) installation: String,
}

impl std::fmt::Debug for NodeCa {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeCa")
            .field("installation", &self.installation)
            .finish_non_exhaustive()
    }
}

/// A signed node certificate.
#[derive(Debug, Clone)]
pub(crate) struct Signed {
    pub(crate) pem: String,
    pub(crate) serial: String,
    pub(crate) not_after: OffsetDateTime,
}

fn internal(e: impl std::fmt::Display) -> OneError {
    OneError::internal(e.to_string())
}

/// The installation a node SAN names: the host of One's public URL.
pub(crate) fn installation_of(public_url: &str) -> String {
    let rest = public_url
        .split_once("://")
        .map_or(public_url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = match authority.strip_prefix('[') {
        // An IPv6 literal: `[::1]:8080`.
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority.split(':').next().unwrap_or(""),
    };
    if host.is_empty() {
        return "one.local".to_owned();
    }
    // A SPIFFE trust domain is lower-case letters, digits, `.`, `-` and `_`.
    host.chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

impl NodeCa {
    /// The CA from its parts.
    fn open(
        cert_pem: &str,
        key_pem: &str,
        sign_pkcs8: &[u8],
        installation: String,
    ) -> Result<Self, OneError> {
        let key = KeyPair::from_pem(key_pem).map_err(internal)?;
        let issuer = Issuer::from_ca_cert_pem(cert_pem, key).map_err(internal)?;
        let sign = Ed25519KeyPair::from_pkcs8(sign_pkcs8).map_err(internal)?;
        Ok(Self {
            issuer,
            ca_pem: cert_pem.to_owned(),
            sign,
            installation,
        })
    }

    /// A CA of its own for `installation`, held in memory (tests): (the CA, its parts).
    #[cfg(test)]
    pub(crate) fn ephemeral(installation: &str) -> (Self, (String, String, Vec<u8>)) {
        let parts = fresh(installation).expect("a CA");
        let ca = Self::open(&parts.0, &parts.1, &parts.2, installation.to_owned()).expect("a CA");
        (ca, parts)
    }

    /// The public half of the command key (32 bytes, raw Ed25519).
    pub(crate) fn command_key(&self) -> Vec<u8> {
        self.sign.public_key().as_ref().to_vec()
    }

    /// Signs `message` with the command key.
    pub(crate) fn sign_command(&self, message: &[u8]) -> Vec<u8> {
        self.sign.sign(message).as_ref().to_vec()
    }

    /// Signs a node's CSR for `server`: the CSR's key is kept, its names are not.
    pub(crate) fn sign(&self, csr_pem: &str, server: &str) -> Result<Signed, OneError> {
        let mut csr = CertificateSigningRequestParams::from_pem(csr_pem).map_err(|_| {
            OneError::invalid("the CSR does not parse or its signature does not verify")
        })?;
        // The `hello` proof is checked as ECDSA P-256: a certificate for another key type could
        // never prove anything.
        if csr.public_key.algorithm() != &rcgen::PKCS_ECDSA_P256_SHA256 {
            return Err(OneError::invalid("the node key must be ECDSA P-256"));
        }
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, server.to_owned());
        csr.params.distinguished_name = dn;
        let san = ever_one_node_proto::identity::node_spiffe_id(&self.installation, server);
        csr.params.subject_alt_names = vec![SanType::URI(
            rcgen::string::Ia5String::try_from(san.as_str())
                .map_err(|_| OneError::invalid("the server id"))?,
        )];
        csr.params.is_ca = IsCa::NoCa;
        csr.params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        csr.params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        csr.params.use_authority_key_identifier_extension = true;
        let mut serial = [0u8; 16];
        rand::rng().fill_bytes(&mut serial);
        serial[0] &= 0x7f;
        serial[0] |= 0x01;
        csr.params.serial_number = Some(SerialNumber::from_slice(&serial));
        let now = OffsetDateTime::now_utc();
        let now = now.replace_nanosecond(0).unwrap_or(now);
        let not_after =
            now + time::Duration::days(i64::from(ever_one_node_proto::identity::CERT_TTL_DAYS));
        csr.params.not_before = now - time::Duration::minutes(5);
        csr.params.not_after = not_after;
        let cert = csr.signed_by(&self.issuer).map_err(internal)?;
        Ok(Signed {
            pem: cert.pem(),
            serial: hex::encode(serial),
            not_after,
        })
    }
}

/// A new CA (self-signed ECDSA P-256, ten years) and command key: (CA PEM, CA key PEM, the
/// command key as PKCS#8).
fn fresh(installation: &str) -> Result<(String, String, Vec<u8>), OneError> {
    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(internal)?;
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(
        DnType::CommonName,
        format!("Ever One node CA ({installation})"),
    );
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let now = OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::minutes(5);
    params.not_after = now + time::Duration::days(3650);
    let cert = params.self_signed(&key).map_err(internal)?;
    let rng = ring::rand::SystemRandom::new();
    let sign = Ed25519KeyPair::generate_pkcs8(&rng)
        .map_err(internal)?
        .as_ref()
        .to_vec();
    Ok((cert.pem(), key.serialize_pem(), sign))
}

/// The installation's node CA, made on first use.
pub(crate) async fn load(deps: &Deps) -> Result<Arc<NodeCa>, OneError> {
    if let Some(ca) = deps.node_ca.get() {
        return Ok(ca.clone());
    }
    let installation = installation_of(&deps.public_url);
    let row = sqlx::query(
        "SELECT cert_pem, key_sealed, sign_sealed FROM p_compute.node_ca WHERE id = $1",
    )
    .bind(ID)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    let (cert_pem, key_pem, sign_pkcs8) =
        if let Some(row) = row {
            let cert: String = row.try_get("cert_pem").map_err(pg)?;
            let key: String = row.try_get("key_sealed").map_err(pg)?;
            let sign: String = row.try_get("sign_sealed").map_err(pg)?;
            let key = deps.sealer.open_str(&key, AAD_CA).map_err(internal)?;
            let sign = deps.sealer.open_str(&sign, AAD_SIGN).map_err(internal)?;
            let sign = STANDARD.decode(sign).map_err(internal)?;
            (cert, key, sign)
        } else {
            let (cert_pem, key_pem, sign) = fresh(&installation)?;
            let inserted = sqlx::query(
            "INSERT INTO p_compute.node_ca (id, cert_pem, key_sealed, sign_sealed, installation)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (id) DO NOTHING",
        )
        .bind(ID)
        .bind(&cert_pem)
        .bind(deps.sealer.seal_str(&key_pem, AAD_CA).map_err(internal)?)
        .bind(deps.sealer.seal_str(&STANDARD.encode(&sign), AAD_SIGN).map_err(internal)?)
        .bind(&installation)
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
            if inserted.rows_affected() == 0 {
                // Another process made it first: use theirs.
                return Box::pin(load(deps)).await;
            }
            (cert_pem, key_pem, sign)
        };
    let ca = Arc::new(NodeCa::open(
        &cert_pem,
        &key_pem,
        &sign_pkcs8,
        installation,
    )?);
    let _ = deps.node_ca.set(ca.clone());
    Ok(ca)
}

// ── the hello check (decisions 8, 8a) ──────────────────────────────────────────────────────

/// Why a node's identity is refused (the agent is told the reason in `bye`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refused {
    /// The node was revoked.
    Revoked,
    /// What the node presented does not prove it is this server of this installation.
    Identity(String),
    /// The check could not be made now (storage): try again shortly.
    Unavailable(String),
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Verifies a presented certificate and its proof: it chains to `ca`, names this installation
/// and `server`, is valid now, is the server's current one (`serial`), and the proof over the
/// hello message is the certificate key's and fresh.
pub(crate) fn verify_certificate(
    ca: &NodeCa,
    server: &str,
    serial: Option<&str>,
    hello: &ever_one_node_proto::Hello,
    now_ms: u64,
) -> Result<(), String> {
    let (Some(cert_pem), Some(proof), Some(at_ms)) = (
        hello.certificate.as_deref(),
        hello.proof.as_deref(),
        hello.proof_at_ms,
    ) else {
        return Err("no certificate and proof".into());
    };
    let (_, pem) = x509_parser::pem::parse_x509_pem(cert_pem.as_bytes())
        .map_err(|_| "the certificate is not PEM".to_owned())?;
    let cert = pem
        .parse_x509()
        .map_err(|_| "the certificate does not parse".to_owned())?;
    let (_, ca_pem) = x509_parser::pem::parse_x509_pem(ca.ca_pem.as_bytes())
        .map_err(|_| "the node CA".to_owned())?;
    let ca_cert = ca_pem.parse_x509().map_err(|_| "the node CA".to_owned())?;
    cert.verify_signature(Some(ca_cert.public_key()))
        .map_err(|_| "the certificate is not from this installation's node CA".to_owned())?;
    let now_secs = i64::try_from(now_ms / 1000).unwrap_or(i64::MAX);
    let validity = cert.validity();
    if validity.not_before.timestamp() > now_secs || validity.not_after.timestamp() < now_secs {
        return Err("the certificate is not valid now".into());
    }
    let names: Vec<(String, String)> = cert
        .subject_alternative_name()
        .ok()
        .flatten()
        .map(|san| {
            san.value
                .general_names
                .iter()
                .filter_map(|name| match name {
                    x509_parser::extensions::GeneralName::URI(uri) => {
                        ever_one_node_proto::identity::parse_node_spiffe(uri)
                    }
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    if names != [(ca.installation.clone(), server.to_owned())] {
        return Err("the certificate names another installation or another server".into());
    }
    if serial.is_some_and(|s| s != hex::encode(cert.raw_serial())) {
        return Err("the certificate is not this server's current one".into());
    }
    if now_ms.abs_diff(at_ms) > ever_one_node_proto::identity::PROOF_WINDOW_MS {
        return Err("the proof is not fresh".into());
    }
    let proof = STANDARD
        .decode(proof)
        .map_err(|_| "the proof is not base64".to_owned())?;
    let message = ever_one_node_proto::identity::hello_message(server, &hello.boot, at_ms);
    ring::signature::UnparsedPublicKey::new(
        &ring::signature::ECDSA_P256_SHA256_ASN1,
        cert.public_key().subject_public_key.data.as_ref(),
    )
    .verify(&message, &proof)
    .map_err(|_| "the proof is not the certificate key's".to_owned())
}

/// The identity a link is admitted with (`certificate` or `token`), or why it is refused.
pub(crate) async fn check_hello(
    deps: &Deps,
    server: &str,
    hello: &ever_one_node_proto::Hello,
) -> Result<&'static str, Refused> {
    let row = sqlx::query(
        "SELECT cert_serial, revoked_at IS NOT NULL AS revoked FROM p_compute.servers WHERE id = $1",
    )
    .bind(server)
    .fetch_optional(&deps.pool)
    .await
    .map_err(|e| Refused::Unavailable(e.to_string()))?
    .ok_or(Refused::Revoked)?;
    if row.try_get::<bool, _>("revoked").unwrap_or(true) {
        return Err(Refused::Revoked);
    }
    let serial: Option<String> = row.try_get("cert_serial").unwrap_or(None);
    if hello.certificate.is_none() {
        // A node that was issued a certificate proves it: a token alone no longer links it.
        return if serial.is_some() {
            Err(Refused::Identity(
                "this server has a node certificate: present it (a lost one is replaced by asking again with the token)".into(),
            ))
        } else {
            Ok(ever_one_node_proto::frame::IDENTITY_TOKEN)
        };
    }
    let ca = load(deps)
        .await
        .map_err(|e| Refused::Unavailable(e.to_string()))?;
    verify_certificate(&ca, server, serial.as_deref(), hello, now_ms())
        .map(|()| ever_one_node_proto::frame::IDENTITY_CERTIFICATE)
        .map_err(Refused::Identity)
}

// ── the certificate route ───────────────────────────────────────────────────────────────────

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CertificateRequest {
    /// The node key's CSR (PEM).
    csr: String,
}

/// `POST /v1/compute/agent/certificate` (bearer = the server token).
pub(crate) async fn certificate(
    axum::extract::State(deps): axum::extract::State<Deps>,
    headers: axum::http::HeaderMap,
    axum::Json(body): axum::Json<CertificateRequest>,
) -> ever_one_http_api::ApiResult<axum::Json<serde_json::Value>> {
    use ever_one_http_api::ApiError;
    let server = crate::servers::server_of(&deps, &headers).await?;
    if body.csr.len() > 16 * 1024 {
        return Err(ApiError::invalid("a CSR is at most 16 KiB"));
    }
    let revoked: bool =
        sqlx::query_scalar("SELECT revoked_at IS NOT NULL FROM p_compute.servers WHERE id = $1")
            .bind(&server)
            .fetch_one(&deps.pool)
            .await
            .map_err(|e| ApiError::from(pg(e)))?;
    if revoked {
        return Err(ApiError::forbidden("this node was revoked"));
    }
    let ca = load(&deps).await?;
    let signed = ca.sign(&body.csr, &server)?;
    sqlx::query("UPDATE p_compute.servers SET cert_serial = $2, cert_not_after = $3 WHERE id = $1")
        .bind(&server)
        .bind(&signed.serial)
        .bind(signed.not_after)
        .execute(&deps.pool)
        .await
        .map_err(|e| ApiError::from(pg(e)))?;
    let issued = OffsetDateTime::now_utc().unix_timestamp();
    let ttl = signed.not_after.unix_timestamp() - issued;
    Ok(axum::Json(serde_json::json!({
        "server": server,
        "certificate": signed.pem,
        "ca": ca.ca_pem,
        "command_key": STANDARD.encode(ca.command_key()),
        // Agent updates must be signed by this key (decision 15), pinned with the command key.
        "release_key": deps.settings.agent_release_public_key,
        "installation": ca.installation,
        "not_after": signed.not_after.unix_timestamp(),
        // Renewed at two thirds of its life (decision 8).
        "renew_at": issued + ttl / 3 * 2,
    })))
}

// ── signing commands (decision 14) ──────────────────────────────────────────────────────────

/// Signs each command with the installation's command key.
pub(crate) struct PgSigner(pub(crate) Deps);

#[async_trait::async_trait]
impl crate::link::CommandSigner for PgSigner {
    async fn sign(&self, server: &str, command: &ever_one_node_proto::Command) -> Option<String> {
        match load(&self.0).await {
            Ok(ca) => Some(STANDARD.encode(ca.sign_command(
                &ever_one_node_proto::identity::command_message(server, command),
            ))),
            Err(e) => {
                tracing::warn!(error = %e, "compute: the command key could not be loaded");
                None
            }
        }
    }
}

// ── revocation (decision 8a) ────────────────────────────────────────────────────────────────

/// `compute.servers.revoke`: the node can never link or get a certificate again; its open link
/// is closed now.
pub(crate) async fn revoke(
    deps: &Deps,
    cx: &ever_one_plugin_api::ActionContext,
    input: &serde_json::Value,
) -> Result<serde_json::Value, OneError> {
    let server = input
        .get("server")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| OneError::invalid("`server` is required"))?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let updated = sqlx::query(
        "UPDATE p_compute.servers SET revoked_at = COALESCE(revoked_at, now())
          WHERE id = $1 AND workspace_id = $2 AND deleted_at IS NULL",
    )
    .bind(server)
    .bind(cx.workspace.to_string())
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    if updated.rows_affected() == 0 {
        return Err(OneError::not_found(format!("server {server}")));
    }
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&cx.principal, "compute.servers_revoked")
            .in_workspace(cx.workspace)
            .target(format!("server:{server}"))
            .data(serde_json::json!({})),
    )
    .await
    .map_err(OneError::from)?;
    crate::servers::announce(&mut tx, &cx.workspace.to_string(), server).await?;
    tx.commit().await.map_err(pg)?;
    deps.links.revoke(server);
    Ok(serde_json::json!({ "server": server, "revoked": true }))
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )]

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use ever_one_node_proto::frame::{Drops, Hello};
    use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};

    use super::{NodeCa, installation_of, verify_certificate};

    /// A node key (PKCS#8) and its CSR.
    fn node() -> (Vec<u8>, String) {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .unwrap()
            .as_ref()
            .to_vec();
        let key = rcgen::KeyPair::try_from(pkcs8.as_slice()).unwrap();
        let csr = rcgen::CertificateParams::default()
            .serialize_request(&key)
            .unwrap()
            .pem()
            .unwrap();
        (pkcs8, csr)
    }

    fn hello(cert: &str, key: &[u8], server: &str, at_ms: u64) -> Hello {
        let rng = ring::rand::SystemRandom::new();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, key, &rng).unwrap();
        let message = ever_one_node_proto::identity::hello_message(server, "boot-1", at_ms);
        let proof = pair.sign(&rng, &message).unwrap();
        Hello {
            protocols: vec![1],
            agent_version: "0.1.0".into(),
            boot: "boot-1".into(),
            role: "node".into(),
            commands: vec![],
            capabilities: std::collections::BTreeMap::new(),
            facts: ever_one_node_proto::Facts::default(),
            dropped: Drops::default(),
            certificate: Some(cert.to_owned()),
            proof: Some(STANDARD.encode(proof.as_ref())),
            proof_at_ms: Some(at_ms),
        }
    }

    fn now() -> u64 {
        u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp()).unwrap() * 1000
    }

    #[test]
    fn a_node_proves_its_certificate_and_only_its_own() {
        let (ca, parts) = NodeCa::ephemeral("one.test");
        let (key, csr) = node();
        let signed = ca.sign(&csr, "srv_1").unwrap();
        let at = now();
        // Known-good control: this installation's certificate for this server, a fresh proof.
        let good = hello(&signed.pem, &key, "srv_1", at);
        assert_eq!(
            verify_certificate(&ca, "srv_1", Some(&signed.serial), &good, at),
            Ok(())
        );

        // Presented as another server.
        assert!(
            verify_certificate(
                &ca,
                "srv_2",
                None,
                &hello(&signed.pem, &key, "srv_2", at),
                at
            )
            .is_err()
        );
        // Not the server's current certificate (it was renewed since).
        assert!(verify_certificate(&ca, "srv_1", Some("00ff"), &good, at).is_err());
        // A stale proof, and one from the future.
        assert!(verify_certificate(&ca, "srv_1", None, &good, at + 10 * 60_000).is_err());
        // A proof by another key than the certificate's.
        let (other_key, _) = node();
        assert!(
            verify_certificate(
                &ca,
                "srv_1",
                None,
                &hello(&signed.pem, &other_key, "srv_1", at),
                at
            )
            .is_err()
        );
        // No certificate.
        let mut bare = good.clone();
        bare.certificate = None;
        assert!(verify_certificate(&ca, "srv_1", None, &bare, at).is_err());

        // A-H04-20: a certificate naming another installation is refused, even from this CA's key.
        let elsewhere = NodeCa::open(&parts.0, &parts.1, &parts.2, "other.test".into()).unwrap();
        let foreign = elsewhere.sign(&csr, "srv_1").unwrap();
        let refused = verify_certificate(
            &ca,
            "srv_1",
            None,
            &hello(&foreign.pem, &key, "srv_1", at),
            at,
        );
        assert!(refused.unwrap_err().contains("another installation"));
        // And one from another installation's CA does not chain.
        let (stranger, _) = NodeCa::ephemeral("one.test");
        let forged = stranger.sign(&csr, "srv_1").unwrap();
        let refused = verify_certificate(
            &ca,
            "srv_1",
            None,
            &hello(&forged.pem, &key, "srv_1", at),
            at,
        );
        assert!(refused.unwrap_err().contains("node CA"));
        // An expired certificate, with a proof made then.
        let later = at + 31 * 24 * 3_600_000;
        let expired = verify_certificate(
            &ca,
            "srv_1",
            None,
            &hello(&signed.pem, &key, "srv_1", later),
            later,
        );
        assert!(expired.unwrap_err().contains("not valid now"));
    }

    #[test]
    fn only_a_p256_node_key_gets_a_certificate() {
        let (ca, _) = NodeCa::ephemeral("one.test");
        let ed = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let csr = rcgen::CertificateParams::default()
            .serialize_request(&ed)
            .unwrap()
            .pem()
            .unwrap();
        assert!(ca.sign(&csr, "srv_1").is_err());
        assert!(ca.sign("not a csr", "srv_1").is_err());
        // Known-good control.
        assert!(ca.sign(&node().1, "srv_1").is_ok());
    }

    #[test]
    fn the_installation_is_the_public_hosts_name() {
        assert_eq!(
            installation_of("https://one-api.ever.co"),
            "one-api.ever.co"
        );
        assert_eq!(installation_of("http://127.0.0.1:8080/x"), "127.0.0.1");
        assert_eq!(installation_of(""), "one.local");
        assert_eq!(
            installation_of("https://u:p@One.Example:443"),
            "one.example"
        );
        assert_eq!(installation_of("http://[::1]:8080/"), "--1");
    }

    #[test]
    fn commands_are_signed_with_the_installations_key() {
        let (ca, _) = NodeCa::ephemeral("one.test");
        let message = b"ever-node-command/v1";
        let sig = ca.sign_command(message);
        ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, ca.command_key())
            .verify(message, &sig)
            .unwrap();
    }
}
