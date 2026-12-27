//! The development Instance CA (spec 016 decision 3): one P-256 CA signs every fake's server
//! certificate (`localhost`, `127.0.0.1`) and the instance client certificates the fake controller
//! issues from CSRs — the shape of Ever One's `:issue-identity` exchange (PS §5.4), for tests only.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use ever_one_instance_proto::spiffe::{instance_spiffe_id, parse_instance_spiffe};
use rcgen::string::Ia5String;
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, CertifiedIssuer,
    DistinguishedName, DnType, DnValue, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
    SanType, SerialNumber,
};
use rustls::RootCertStore;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use time::OffsetDateTime;

/// Whether a fake asks for a client certificate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientAuth {
    /// Never (plain server TLS).
    None,
    /// Asked for, verified against the dev CA when presented, not required (the controller:
    /// enrollment is anonymous, every other route answers `401` without one).
    Optional,
    /// Required (the inference gateway, bao-edge).
    Required,
}

/// A certificate the CA signed from a CSR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedCert {
    /// The certificate (PEM).
    pub pem: String,
    /// Its serial (lowercase hex of the raw serial bytes).
    pub serial_hex: String,
    /// When it expires.
    pub not_after: OffsetDateTime,
    /// The instance its SPIFFE URI SAN names.
    pub instance_id: String,
}

/// The development Instance CA and the one server certificate every fake presents.
pub struct DevCa {
    issuer: CertifiedIssuer<'static, KeyPair>,
    server_cert_pem: String,
    server_key_pem: String,
}

impl std::fmt::Debug for DevCa {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevCa").finish_non_exhaustive()
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn random_serial() -> anyhow::Result<SerialNumber> {
    let mut bytes = [0_u8; 8];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
        .map_err(|_| anyhow::anyhow!("no randomness"))?;
    // A positive DER integer: clear the top bit.
    bytes[0] &= 0x7f;
    bytes[0] |= 0x01;
    Ok(SerialNumber::from(bytes.to_vec()))
}

fn dn_text(value: &DnValue) -> Option<String> {
    match value {
        DnValue::Utf8String(s) => Some(s.clone()),
        DnValue::PrintableString(s) => Some(s.as_str().to_owned()),
        DnValue::Ia5String(s) => Some(s.as_str().to_owned()),
        _ => None,
    }
}

/// The instance a certificate's SPIFFE URI SAN names (`spiffe://one.ever.co/instance/<id>`).
#[must_use]
pub fn instance_id_of(cert_der: &[u8]) -> Option<String> {
    let (_, cert) = x509_parser::parse_x509_certificate(cert_der).ok()?;
    let san = cert.subject_alternative_name().ok().flatten()?;
    san.value.general_names.iter().find_map(|name| match name {
        x509_parser::extensions::GeneralName::URI(uri) => parse_instance_spiffe(uri, false),
        _ => None,
    })
}

fn serial_and_expiry(pem: &str) -> anyhow::Result<(String, OffsetDateTime)> {
    let der = CertificateDer::from_pem_slice(pem.as_bytes()).context("the certificate PEM")?;
    let (_, cert) = x509_parser::parse_x509_certificate(der.as_ref()).context("the certificate")?;
    let not_after = OffsetDateTime::from_unix_timestamp(cert.validity().not_after.timestamp())
        .unwrap_or(OffsetDateTime::UNIX_EPOCH);
    Ok((hex::encode(cert.raw_serial()), not_after))
}

fn now_seconds() -> OffsetDateTime {
    let now = OffsetDateTime::now_utc();
    now.replace_nanosecond(0).unwrap_or(now)
}

fn ttl(ttl: Duration) -> time::Duration {
    time::Duration::seconds(i64::try_from(ttl.as_secs()).unwrap_or(i64::MAX / 4))
}

impl DevCa {
    /// A fresh CA and its server certificate (`localhost`, `127.0.0.1`).
    ///
    /// # Errors
    /// Key generation or signing.
    pub fn new() -> anyhow::Result<Self> {
        let mut params = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, "ever-one instance CA (fake, dev only)");
        params.distinguished_name = dn;
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        params.not_before = OffsetDateTime::now_utc() - time::Duration::hours(1);
        params.not_after = OffsetDateTime::now_utc() + time::Duration::days(365);
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
        let issuer = CertifiedIssuer::self_signed(params, key)?;

        let mut leaf = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, "ever-one instance fakes (dev only)");
        leaf.distinguished_name = dn;
        leaf.subject_alt_names = vec![
            SanType::DnsName(Ia5String::try_from("localhost")?),
            SanType::IpAddress(std::net::IpAddr::from([127, 0, 0, 1])),
        ];
        leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        leaf.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        leaf.use_authority_key_identifier_extension = true;
        leaf.not_before = OffsetDateTime::now_utc() - time::Duration::hours(1);
        leaf.not_after = OffsetDateTime::now_utc() + time::Duration::days(365);
        let server_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
        let server = leaf.signed_by(&server_key, &issuer)?;
        Ok(Self {
            server_cert_pem: server.pem(),
            server_key_pem: server_key.serialize_pem(),
            issuer,
        })
    }

    /// The CA certificate (PEM): the trust anchor for every fake and the `ca_chain` of enrollment.
    #[must_use]
    pub fn ca_pem(&self) -> String {
        self.issuer.pem()
    }

    fn roots(&self) -> anyhow::Result<RootCertStore> {
        let mut roots = RootCertStore::empty();
        roots
            .add(self.issuer.der().clone())
            .context("the dev CA as a root")?;
        Ok(roots)
    }

    /// A server configuration presenting the fakes' certificate (ring provider, ALPN `http/1.1`).
    ///
    /// # Errors
    /// TLS configuration.
    pub fn server_config(
        &self,
        client_auth: ClientAuth,
    ) -> anyhow::Result<Arc<rustls::ServerConfig>> {
        let provider = provider();
        let certs: Vec<CertificateDer<'static>> =
            CertificateDer::pem_slice_iter(self.server_cert_pem.as_bytes())
                .collect::<Result<_, _>>()
                .context("the server certificate")?;
        let key = PrivateKeyDer::from_pem_slice(self.server_key_pem.as_bytes())
            .context("the server key")?;
        let builder = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .context("TLS versions")?;
        let mut config = match client_auth {
            ClientAuth::None => builder.with_no_client_auth().with_single_cert(certs, key)?,
            ClientAuth::Optional | ClientAuth::Required => {
                let verifier =
                    WebPkiClientVerifier::builder_with_provider(Arc::new(self.roots()?), provider);
                let verifier = if client_auth == ClientAuth::Optional {
                    verifier.allow_unauthenticated().build()
                } else {
                    verifier.build()
                }
                .context("the client certificate verifier")?;
                builder
                    .with_client_cert_verifier(verifier)
                    .with_single_cert(certs, key)?
            }
        };
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }

    /// Signs an instance CSR (`ins_<id>`, URI SAN `spiffe://one.ever.co/instance/<id>`) for `ttl`,
    /// as a client-auth certificate. A CSR whose CN and SAN disagree, or with no instance SAN, is
    /// refused.
    ///
    /// # Errors
    /// An unreadable or inconsistent CSR; signing.
    pub fn sign_csr(&self, csr_pem: &str, ttl_for: Duration) -> anyhow::Result<SignedCert> {
        self.sign_csr_aged(csr_pem, ttl_for, Duration::ZERO)
    }

    /// [`Self::sign_csr`], for a certificate that has already lived for `age` of its lifetime.
    ///
    /// # Errors
    /// The same.
    pub fn sign_csr_aged(
        &self,
        csr_pem: &str,
        ttl_for: Duration,
        age: Duration,
    ) -> anyhow::Result<SignedCert> {
        let mut csr =
            CertificateSigningRequestParams::from_pem(csr_pem).context("the CSR does not parse")?;
        let cn = csr
            .params
            .distinguished_name
            .get(&DnType::CommonName)
            .and_then(dn_text)
            .context("the CSR has no common name")?;
        let ids: Vec<String> = csr
            .params
            .subject_alt_names
            .iter()
            .filter_map(|san| match san {
                SanType::URI(uri) => parse_instance_spiffe(uri.as_str(), false),
                _ => None,
            })
            .collect();
        let [instance_id] = ids.as_slice() else {
            anyhow::bail!("the CSR must carry exactly one instance SPIFFE URI SAN");
        };
        anyhow::ensure!(
            cn == format!("ins_{instance_id}"),
            "the CSR's common name `{cn}` does not name instance `{instance_id}`"
        );
        csr.params.is_ca = IsCa::NoCa;
        csr.params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        csr.params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        csr.params.use_authority_key_identifier_extension = true;
        csr.params.serial_number = Some(random_serial()?);
        let now = now_seconds();
        csr.params.not_before = now - ttl(age);
        csr.params.not_after = csr.params.not_before + ttl(ttl_for);
        let cert = csr.signed_by(&self.issuer).context("sign the CSR")?;
        let pem = cert.pem();
        let (serial_hex, not_after) = serial_and_expiry(&pem)?;
        Ok(SignedCert {
            pem,
            serial_hex,
            not_after,
            instance_id: instance_id.clone(),
        })
    }

    /// A client certificate and key for `instance_id` made directly (tests that skip enrollment).
    /// Returns `(cert_pem, key_pem)`.
    ///
    /// # Errors
    /// Key generation or signing.
    pub fn issue_instance(
        &self,
        instance_id: &str,
        ttl_for: Duration,
    ) -> anyhow::Result<(String, String)> {
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
        let mut params = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, format!("ins_{instance_id}"));
        params.distinguished_name = dn;
        params.subject_alt_names = vec![SanType::URI(Ia5String::try_from(
            instance_spiffe_id(instance_id).as_str(),
        )?)];
        let csr = params.serialize_request(&key)?.pem()?;
        let signed = self.sign_csr(&csr, ttl_for)?;
        Ok((signed.pem, key.serialize_pem()))
    }

    /// A client configuration trusting the dev CA only, presenting `identity` (`(cert_pem,
    /// key_pem)`) when given — for tests talking to the fakes directly.
    ///
    /// # Errors
    /// Unreadable PEM; TLS configuration.
    pub fn client_config(
        &self,
        identity: Option<(&str, &str)>,
    ) -> anyhow::Result<rustls::ClientConfig> {
        let builder = rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .context("TLS versions")?
            .with_root_certificates(self.roots()?);
        Ok(match identity {
            None => builder.with_no_client_auth(),
            Some((cert_pem, key_pem)) => {
                let chain: Vec<CertificateDer<'static>> =
                    CertificateDer::pem_slice_iter(cert_pem.as_bytes())
                        .collect::<Result<_, _>>()
                        .context("the client certificate")?;
                let key =
                    PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).context("the client key")?;
                builder
                    .with_client_auth_cert(chain, key)
                    .context("the client certificate and key")?
            }
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

    use std::time::Duration;

    use rcgen::string::Ia5String;
    use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, SanType};

    use super::{DevCa, instance_id_of};

    fn csr(cn: &str, san_id: &str) -> String {
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let mut params = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, cn);
        params.distinguished_name = dn;
        params.subject_alt_names = vec![SanType::URI(
            Ia5String::try_from(format!("spiffe://one.ever.co/instance/{san_id}")).unwrap(),
        )];
        params.serialize_request(&key).unwrap().pem().unwrap()
    }

    /// The agent's CSR (P-256, CN `ins_<id>`, URI SAN) comes back as a client certificate that
    /// chains to the CA and names the instance.
    #[test]
    fn a_csr_round_trips_into_a_client_certificate() {
        let ca = DevCa::new().unwrap();
        let signed = ca
            .sign_csr(&csr("ins_i-1", "i-1"), Duration::from_hours(7 * 24))
            .unwrap();
        assert_eq!(signed.instance_id, "i-1");
        assert!(!signed.serial_hex.is_empty());
        let der = rustls::pki_types::CertificateDer::from(
            x509_parser::pem::parse_x509_pem(signed.pem.as_bytes())
                .unwrap()
                .1
                .contents,
        );
        assert_eq!(instance_id_of(der.as_ref()).as_deref(), Some("i-1"));
        let (_, cert) = x509_parser::parse_x509_certificate(der.as_ref()).unwrap();
        let (_, ca_cert) = x509_parser::pem::parse_x509_pem(ca.ca_pem().as_bytes()).unwrap();
        let ca_cert = ca_cert.parse_x509().unwrap();
        cert.verify_signature(Some(ca_cert.public_key())).unwrap();
        let lifetime =
            cert.validity().not_after.timestamp() - cert.validity().not_before.timestamp();
        assert_eq!(lifetime, 7 * 86_400);
        assert!(
            ca.sign_csr(&csr("ins_other", "i-1"), Duration::from_secs(60))
                .is_err()
        );
        assert!(ca.sign_csr("not a csr", Duration::from_secs(60)).is_err());
        assert!(ca.server_config(super::ClientAuth::Required).is_ok());
        assert!(ca.client_config(None).is_ok());
    }
}
