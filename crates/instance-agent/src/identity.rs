//! The instance identity (IA §3.3–§3.4): a P-256 key generated on the machine (tmpfs in the image,
//! never leaving it), the 7-day certificate Ever One issued (URI SAN
//! `spiffe://one.ever.co/instance/<id>`), and the TLS client configuration built from them.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, SanType};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use time::OffsetDateTime;

/// The identity files.
#[derive(Debug, Clone)]
pub struct IdentityFiles {
    /// `key.pem` (0600).
    pub key: PathBuf,
    /// `cert.pem`.
    pub cert: PathBuf,
    /// `ca.pem` (the chain Ever One returned).
    pub ca: PathBuf,
}

impl IdentityFiles {
    /// The files in `dir`.
    #[must_use]
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            key: dir.join("key.pem"),
            cert: dir.join("cert.pem"),
            ca: dir.join("ca.pem"),
        }
    }
}

/// A new key and its CSR (CN `ins_<id>`, URI SAN the instance's SPIFFE id).
///
/// # Errors
/// Key generation or encoding.
pub fn key_and_csr(instance_id: &str) -> anyhow::Result<(KeyPair, String)> {
    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).context("generate the key")?;
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, format!("ins_{instance_id}"));
    params.distinguished_name = dn;
    let spiffe = ever_one_instance_proto::spiffe::instance_spiffe_id(instance_id);
    params.subject_alt_names = vec![SanType::URI(
        rcgen::string::Ia5String::try_from(spiffe.as_str()).context("the SPIFFE id")?,
    )];
    let csr = params
        .serialize_request(&key)
        .context("the CSR")?
        .pem()
        .context("the CSR PEM")?;
    Ok((key, csr))
}

/// Writes a file only its owner may read (0600 on unix), replacing what was there.
///
/// # Errors
/// I/O.
pub fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    file.write_all(contents)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)
}

/// What a certificate says about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertInfo {
    /// The serial (hex).
    pub serial: String,
    /// Not before.
    pub not_before: OffsetDateTime,
    /// Not after.
    pub not_after: OffsetDateTime,
    /// The instance its SPIFFE URI names.
    pub instance_id: Option<String>,
}

impl CertInfo {
    /// When to renew: at `fraction` of the lifetime.
    #[must_use]
    pub fn renew_at(&self, fraction: f64) -> OffsetDateTime {
        let life = (self.not_after - self.not_before).whole_seconds();
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_precision_loss,
            reason = "a 7-day lifetime in seconds is exact in f64"
        )]
        let at = (life as f64 * fraction) as i64;
        self.not_before + time::Duration::seconds(at)
    }
}

/// Reads the leaf of a PEM chain.
///
/// # Errors
/// Not a certificate.
pub fn cert_info(pem: &str) -> anyhow::Result<CertInfo> {
    let der = CertificateDer::pem_slice_iter(pem.as_bytes())
        .next()
        .context("no certificate in the PEM")?
        .context("the certificate PEM")?;
    let (_, cert) = x509_parser::parse_x509_certificate(der.as_ref()).context("the certificate")?;
    let to_time = |t: x509_parser::time::ASN1Time| {
        OffsetDateTime::from_unix_timestamp(t.timestamp()).unwrap_or(OffsetDateTime::UNIX_EPOCH)
    };
    let instance_id = cert
        .subject_alternative_name()
        .ok()
        .flatten()
        .and_then(|san| {
            san.value.general_names.iter().find_map(|name| match name {
                x509_parser::extensions::GeneralName::URI(uri) => {
                    ever_one_instance_proto::spiffe::parse_instance_spiffe(uri, false)
                }
                _ => None,
            })
        });
    Ok(CertInfo {
        serial: hex::encode(cert.raw_serial()),
        not_before: to_time(cert.validity().not_before),
        not_after: to_time(cert.validity().not_after),
        instance_id,
    })
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// The roots a client trusts for the controller and Ever One: the public web PKI plus `extra`
/// (PEM; the image's trust directory, or a test's fake CA).
///
/// # Errors
/// An unreadable extra file.
pub fn server_roots(extra: Option<&Path>) -> anyhow::Result<rustls::RootCertStore> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(path) = extra {
        let pem = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
        for cert in CertificateDer::pem_slice_iter(&pem) {
            roots
                .add(cert.context("a trust anchor")?)
                .context("a trust anchor")?;
        }
    }
    Ok(roots)
}

/// The roots for the controller's and Ever One's tailnet endpoints (spec 016 decision 8): only the
/// `ca_chain` enrollment returned (`ca.pem`), plus `extra` (a self-host's private CA, a test's fake).
///
/// # Errors
/// An unreadable or empty trust set.
pub fn tailnet_roots(
    files: &IdentityFiles,
    extra: Option<&Path>,
) -> anyhow::Result<rustls::RootCertStore> {
    let mut roots = rustls::RootCertStore::empty();
    for path in std::iter::once(files.ca.as_path()).chain(extra) {
        let Ok(pem) = std::fs::read(path) else {
            continue;
        };
        for cert in CertificateDer::pem_slice_iter(&pem) {
            roots
                .add(cert.context("a trust anchor")?)
                .context("a trust anchor")?;
        }
    }
    anyhow::ensure!(!roots.is_empty(), "no trust anchor: ca.pem is missing");
    Ok(roots)
}

/// A TLS client without a client certificate (the public enrollment call).
///
/// # Errors
/// TLS configuration.
pub fn anonymous_tls(extra: Option<&Path>) -> anyhow::Result<rustls::ClientConfig> {
    Ok(rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .context("TLS versions")?
        .with_root_certificates(server_roots(extra)?)
        .with_no_client_auth())
}

/// A TLS client presenting the instance certificate (every mTLS route, the link, bao-edge), trusting
/// [`tailnet_roots`] only.
///
/// # Errors
/// Missing or unreadable identity files.
pub fn mtls(files: &IdentityFiles, extra: Option<&Path>) -> anyhow::Result<rustls::ClientConfig> {
    let cert_pem = std::fs::read(&files.cert).context("cert.pem")?;
    let mut chain: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&cert_pem)
        .collect::<Result<_, _>>()
        .context("cert.pem")?;
    if let Ok(ca) = std::fs::read(&files.ca) {
        for cert in CertificateDer::pem_slice_iter(&ca) {
            chain.push(cert.context("ca.pem")?);
        }
    }
    let key = PrivateKeyDer::from_pem_file(&files.key).context("key.pem")?;
    rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .context("TLS versions")?
        .with_root_certificates(tailnet_roots(files, extra)?)
        .with_client_auth_cert(chain, key)
        .context("the instance certificate and key")
}

/// An HTTP client over [`mtls`].
///
/// # Errors
/// As [`mtls`].
pub fn mtls_http(files: &IdentityFiles, extra: Option<&Path>) -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .use_preconfigured_tls(mtls(files, extra)?)
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .context("the HTTP client")
}

/// Whether a certificate's public key is `raw` (the key bits a CSR was made from).
#[must_use]
pub fn cert_matches_key(cert_pem: &str, raw: &[u8]) -> bool {
    let Some(der) = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
        .next()
        .and_then(Result::ok)
    else {
        return false;
    };
    x509_parser::parse_x509_certificate(&der)
        .is_ok_and(|(_, cert)| cert.public_key().subject_public_key.data.as_ref() == raw)
}

/// Completes a renewal's swap: every `<file>.pem.new` replaces its file (key first). Run at start
/// and after writing, so a crash between renames never leaves a key and a certificate that differ.
///
/// # Errors
/// A rename failed.
pub fn finish_swap(files: &IdentityFiles) -> std::io::Result<()> {
    let pending = |p: &Path| p.with_extension("pem.new");
    if !pending(&files.cert).exists() && !pending(&files.key).exists() {
        return Ok(());
    }
    if pending(&files.key).exists() && !pending(&files.cert).exists() {
        // The certificate never arrived: the old pair still matches.
        return std::fs::remove_file(pending(&files.key));
    }
    for p in [&files.key, &files.cert, &files.ca] {
        if pending(p).exists() {
            std::fs::rename(pending(p), p)?;
        }
    }
    Ok(())
}

/// An mTLS HTTP client rebuilt after every renewal (relay, bao-edge, the Runtime API).
#[derive(Debug)]
pub struct MtlsClient {
    source: Option<(IdentityFiles, Option<PathBuf>)>,
    client: std::sync::RwLock<reqwest::Client>,
}

impl MtlsClient {
    /// From the identity files (trusting [`tailnet_roots`]).
    ///
    /// # Errors
    /// As [`mtls_http`].
    pub fn new(
        files: &IdentityFiles,
        extra: Option<&Path>,
    ) -> anyhow::Result<std::sync::Arc<Self>> {
        Ok(std::sync::Arc::new(Self {
            client: std::sync::RwLock::new(mtls_http(files, extra)?),
            source: Some((files.clone(), extra.map(Path::to_path_buf))),
        }))
    }

    /// A fixed client (tests).
    #[must_use]
    pub fn fixed(client: reqwest::Client) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            source: None,
            client: std::sync::RwLock::new(client),
        })
    }

    /// The current client.
    #[must_use]
    pub fn get(&self) -> reqwest::Client {
        self.client
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Re-reads the identity files (after a renewal or a rotation).
    ///
    /// # Errors
    /// As [`mtls_http`].
    pub fn rebuild(&self) -> anyhow::Result<()> {
        if let Some((files, extra)) = &self.source {
            let client = mtls_http(files, extra.as_deref())?;
            *self
                .client
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = client;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{cert_info, key_and_csr};

    #[test]
    fn the_csr_names_the_instance() {
        let (_key, csr) = key_and_csr("0192f4a0-7c3e-7d2a-9b1e-3c5d8e2f4a61").unwrap();
        assert!(csr.contains("BEGIN CERTIFICATE REQUEST"));
        let parsed = rcgen::CertificateSigningRequestParams::from_pem(&csr).unwrap();
        let sans = format!("{:?}", parsed.params.subject_alt_names);
        assert!(
            sans.contains("spiffe://one.ever.co/instance/0192f4a0"),
            "{sans}"
        );
        assert!(cert_info("not a cert").is_err());
    }
}
