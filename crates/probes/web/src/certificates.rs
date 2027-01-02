//! The `certificates` probe and [`certificate_item`]: TLS certificates on the host's disk.
//!
//! A certificate is public: its names, issuer and dates are what every client of the site sees.
//! Its **private key is never read**: a file whose name starts with `privkey` or ends with `.key`
//! is refused before it is opened, and of a PEM file only its `CERTIFICATE` blocks are decoded,
//! so a key block kept in the same file (as some setups do) never reaches an item.

use std::fmt::Write as _;

use async_trait::async_trait;
use base64::Engine as _;
use ever_one_discovery_api::{Host, Item, Probe, Skip, kinds};
use x509_parser::extensions::GeneralName;
use x509_parser::public_key::PublicKey;

use crate::MAX_CERTIFICATES;
use crate::files::{clip, file_name};
use crate::site::{display, fit};

/// Where certbot keeps the current certificate of each lineage.
const LIVE: &str = "/etc/letsencrypt/live";

/// Where certbot keeps how it renews each lineage.
const RENEWAL: &str = "/etc/letsencrypt/renewal";

/// The most names one certificate item lists.
const MAX_CERT_NAMES: usize = 200;

/// Reports the certificates certbot manages: `/etc/letsencrypt/live/<name>/cert.pem` (or the
/// first certificate of `fullchain.pem`) for each lineage, at most
/// [`MAX_CERTIFICATES`](crate::MAX_CERTIFICATES). Skips when `/etc/letsencrypt/live` does not
/// exist.
#[derive(Debug, Clone, Copy, Default)]
pub struct Certificates;

#[async_trait]
impl Probe for Certificates {
    fn id(&self) -> &'static str {
        "certificates"
    }

    async fn scan(&self, host: &Host) -> Result<Vec<Item>, Skip> {
        if !host.is_dir(LIVE) {
            return Err(Skip::because("no /etc/letsencrypt/live on this host"));
        }
        let mut items = Vec::new();
        for lineage in host.list(LIVE) {
            if items.len() >= MAX_CERTIFICATES {
                break;
            }
            let dir = format!("{LIVE}/{lineage}");
            if lineage.starts_with('.') || !host.is_dir(&dir) {
                continue;
            }
            let path = ["cert.pem", "fullchain.pem"]
                .iter()
                .map(|file| format!("{dir}/{file}"))
                .find(|path| host.is_file(path));
            if let Some(mut item) = path.and_then(|path| certificate_item(host, &path)) {
                self.id().clone_into(&mut item.probe);
                items.push(item);
            }
        }
        Ok(items)
    }
}

/// The `certificate` item of the host's file `path`: its first `CERTIFICATE` block. `None` when
/// the file cannot be read, holds no certificate, or is named like a private key (`privkey*`,
/// `*.key`), which is then not even opened.
///
/// Key `certificate:<path>`; name the first DNS name, else the subject's common name, else the
/// file name. The site probes call this for every certificate their configuration names, so a
/// certificate outside Let's Encrypt is reported too; two reports of one path are one item.
#[must_use]
pub fn certificate_item(host: &Host, path: &str) -> Option<Item> {
    if private_key_name(file_name(path)) {
        return None;
    }
    if let Some(resolved) = host.resolve(path) {
        let target = resolved
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        if target.is_some_and(|name| private_key_name(&name)) {
            return None;
        }
    }
    let bytes = host.read_bytes(path)?;
    let der = pem_certificates(&String::from_utf8_lossy(&bytes))
        .into_iter()
        .next()?;
    let facts = parse_certificate(&der)?;
    let renewal = lineage(path)
        .filter(|name| host.is_file(&format!("{RENEWAL}/{name}.conf")))
        .map(|_| "certbot");
    let name = facts
        .dns
        .first()
        .or(facts.common_name.as_ref())
        .map_or_else(|| display(file_name(path)), |name| display(name));
    let mut names: Vec<String> = facts.dns.clone();
    names.sort();
    names.dedup();
    if names.is_empty() {
        names.extend(facts.common_name.clone());
    }
    names.truncate(MAX_CERT_NAMES);
    let mut item = Item::new(kinds::CERTIFICATE, path, name)
        .attr("names", names)
        .attr("issuer", facts.issuer)
        .attr("not_before", rfc3339(facts.not_before))
        .attr("not_after", rfc3339(facts.not_after))
        .attr("self_signed", facts.self_signed)
        .attr("path", clip(path))
        .attr("renewal", renewal)
        .attr("key_type", facts.key_type)
        .attr("key_bits", facts.key_bits)
        .attr("serial", facts.serial);
    fit(&mut item, &["names"]);
    Some(item)
}

/// Whether a file called `name` is named like a private key.
fn private_key_name(name: &str) -> bool {
    name.get(..7)
        .is_some_and(|head| head.eq_ignore_ascii_case("privkey"))
        || name
            .rsplit_once('.')
            .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("key"))
}

/// The certbot lineage of a path under `/etc/letsencrypt/live/<name>/`.
fn lineage(path: &str) -> Option<&str> {
    let rest = path.strip_prefix(LIVE)?.strip_prefix('/')?;
    let (name, file) = rest.split_once('/')?;
    (!name.is_empty() && !file.is_empty()).then_some(name)
}

/// The DER bytes of every `CERTIFICATE` block of a PEM text, in order. Every other block (a
/// `PRIVATE KEY`, an `EC PARAMETERS`) is skipped without being decoded. CRLF line ends and
/// blank lines are tolerated; a block that is not valid base64 is skipped.
pub(crate) fn pem_certificates(text: &str) -> Vec<Vec<u8>> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut out = Vec::new();
    let mut body: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        match body.as_mut() {
            // A certificate starts, or starts over when the one before never ended.
            _ if line == BEGIN => body = Some(String::new()),
            None => {}
            Some(_) if line == END => {
                if let Some(text) = body.take()
                    && let Ok(der) = base64::engine::general_purpose::STANDARD.decode(text)
                {
                    out.push(der);
                }
            }
            // Another block starts before this one ended: this one was not a certificate.
            Some(_) if line.starts_with("-----") => body = None,
            Some(text) => text.push_str(line),
        }
        if out.len() >= MAX_CERTIFICATES {
            break;
        }
    }
    out
}

/// What an item says about one certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CertificateFacts {
    /// DNS subject alternative names, in the certificate's order.
    pub(crate) dns: Vec<String>,
    /// The subject's common name.
    pub(crate) common_name: Option<String>,
    /// The issuer's organisation, else its common name.
    pub(crate) issuer: Option<String>,
    /// Start of validity, seconds since the Unix epoch.
    pub(crate) not_before: i64,
    /// End of validity, seconds since the Unix epoch.
    pub(crate) not_after: i64,
    /// Issuer and subject are the same name.
    pub(crate) self_signed: bool,
    /// `rsa`, `ec`, `ed25519`, `ed448` or `dsa`.
    pub(crate) key_type: Option<&'static str>,
    /// The public key's size, when known.
    pub(crate) key_bits: Option<usize>,
    /// The serial number in lower-case hex.
    pub(crate) serial: String,
}

/// The facts of a DER certificate; `None` when it does not parse.
pub(crate) fn parse_certificate(der: &[u8]) -> Option<CertificateFacts> {
    let (_, cert) = x509_parser::parse_x509_certificate(der).ok()?;
    let text = |value: &x509_parser::x509::AttributeTypeAndValue<'_>| value.as_str().ok().map(clip);
    let dns: Vec<String> = cert
        .subject_alternative_name()
        .ok()
        .flatten()
        .map_or_default(|san| {
            san.value
                .general_names
                .iter()
                .filter_map(|name| match name {
                    GeneralName::DNSName(dns) => Some(clip(dns)),
                    _ => None,
                })
                .collect()
        });
    let common_name = cert.subject().iter_common_name().next().and_then(text);
    let issuer = cert
        .issuer()
        .iter_organization()
        .next()
        .and_then(text)
        .or_else(|| cert.issuer().iter_common_name().next().and_then(text));
    let spki = cert.public_key();
    let (key_type, key_bits) = match spki.parsed() {
        Ok(PublicKey::RSA(key)) => (Some("rsa"), Some(key.key_size())),
        Ok(PublicKey::EC(point)) => (Some("ec"), Some(point.key_size())),
        Ok(PublicKey::DSA(_)) => (Some("dsa"), None),
        _ => match spki.algorithm.algorithm.to_id_string().as_str() {
            "1.3.101.112" => (Some("ed25519"), Some(256)),
            "1.3.101.113" => (Some("ed448"), Some(456)),
            _ => (None, None),
        },
    };
    let serial = cert
        .tbs_certificate
        .raw_serial()
        .iter()
        .fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        });
    Some(CertificateFacts {
        dns,
        common_name,
        issuer,
        not_before: cert.validity().not_before.timestamp(),
        not_after: cert.validity().not_after.timestamp(),
        self_signed: cert.issuer().as_raw() == cert.subject().as_raw(),
        key_type,
        key_bits: key_bits.filter(|bits| *bits > 0),
        serial: clip(&serial),
    })
}

/// `seconds` since the Unix epoch as an RFC 3339 UTC time: `2027-02-11T09:30:00Z`.
pub(crate) fn rfc3339(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let time = seconds.rem_euclid(86_400);
    // Civil date from a day count (H. Hinnant's algorithm), valid for the whole i64 day range
    // a certificate can carry.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time / 3_600,
        time % 3_600 / 60,
        time % 60
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;

    use ever_one_discovery_api::{Host, Probe};

    use super::{Certificates, certificate_item, parse_certificate, pem_certificates, rfc3339};

    /// A self-signed RSA certificate made for these tests (`openssl req -x509 -newkey rsa:2048
    /// -subj "/CN=shop.example/O=Example Org" -addext
    /// "subjectAltName=DNS:shop.example,DNS:www.shop.example"`); its key was thrown away.
    pub(crate) const SHOP: &str = "-----BEGIN CERTIFICATE-----
MIIDZjCCAk6gAwIBAgIUZCRM0fGbYwfKa7DLbU+qWMhgVzwwDQYJKoZIhvcNAQEL
BQAwLTEVMBMGA1UEAwwMc2hvcC5leGFtcGxlMRQwEgYDVQQKDAtFeGFtcGxlIE9y
ZzAeFw0yNjExMTMwODQwMzhaFw0zNjExMTAwODQwMzhaMC0xFTATBgNVBAMMDHNo
b3AuZXhhbXBsZTEUMBIGA1UECgwLRXhhbXBsZSBPcmcwggEiMA0GCSqGSIb3DQEB
AQUAA4IBDwAwggEKAoIBAQDfLHTJ8nOcC6an3zROHU4hGDGzOoGB1pdeCNMf8n/a
jycl4snVjpVjjMmvwrwo1IGFIyg+mevZPBFVR/xrB5qcJ4nWKOb9DklBJDA2V0uL
kuBYSmmzaE+Wi+KqqQNXjMosdBojPFyuFRyUuSaqWqxBeOnZRcH0LLvvqAd8drwc
krWkkOzbCvZTal10gNTmSWlCjmPlb6qSpD6tB02KJYbGKuVuZowx4ZQa2YxhfgDV
aEv0f+Y0zNkJUkTH7UN7tIKMWz1+OQZl5ozIxZbu92ZINHf/QrLWbUgsIs5fOg7d
jTP2BuRgpQBoyEJlZBzA5ipbfloAcArW5oPFtSo4pc8ZAgMBAAGjfjB8MB0GA1Ud
DgQWBBQVZKqS9rM0TcfI9/Us7uuoo/N/DDAfBgNVHSMEGDAWgBQVZKqS9rM0TcfI
9/Us7uuoo/N/DDAPBgNVHRMBAf8EBTADAQH/MCkGA1UdEQQiMCCCDHNob3AuZXhh
bXBsZYIQd3d3LnNob3AuZXhhbXBsZTANBgkqhkiG9w0BAQsFAAOCAQEAa9dPcdxc
NftwutftcWYzWHBbGDuUW3a3oxHMBEVBamlOrtMwKqNkm5s7hivBBG2HyY6bYzRV
b531O10GjDhm1gKCwdG1YMqP6T/yiAULHCQszVb+PVBj9YFXM1UxX7o9tv3gp2/B
u9cG/lSwaqkbMZa4mN+ML8Zc06ZPYB3QuS+xKWiRDI1JvAN+7jdPi2BlJARd6Biw
rBmYAz19dN50cGXuvcwCoXYHkF0d5dBaZ0Jej9dnzqGRQeRSc0pTjuGkuWybMppO
jDT1mW/7ZwhbW8iivyN9/zpq+a13t0Wv8UspPNxSpDiogb77XV6j+gOF/EXp/SL5
m4E7tiYc7YgqGA==
-----END CERTIFICATE-----
";

    /// An EC certificate for `api.example`, signed by [`ROOT`].
    pub(crate) const API: &str = "-----BEGIN CERTIFICATE-----
MIIBsTCCAVigAwIBAgIUDyJ5ZElLRL9WR2KRI8K2boR6tq8wCgYIKoZIzj0EAwIw
LTEWMBQGA1UEAwwNSW50ZXJuYWwgUm9vdDETMBEGA1UECgwKRXhhbXBsZSBDQTAe
Fw0yNjExMTMwODQwMzhaFw0zNjExMTAwODQwMzhaMBYxFDASBgNVBAMMC2FwaS5l
eGFtcGxlMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE8quuKvVxFZ5G93XF2xiY
Y/GKfRo0MwdVhaCO4owaNOcbCxSe2qbfg+gEzEUF/Umea70dOQCljHthQEixWEeL
06NtMGswKQYDVR0RBCIwIIILYXBpLmV4YW1wbGWCEWFkbWluLmFwaS5leGFtcGxl
MB0GA1UdDgQWBBRfditdCIbBtSD1RPnqadYHry3fHDAfBgNVHSMEGDAWgBQy2v2W
/FKcEzL9sGW0w1ojfm9kXjAKBggqhkjOPQQDAgNHADBEAiBm+y7M/UBwqLBUcYTi
eIhndTwC+rFq/k4b/nxFeqfS7wIgVYVe60NAoq4usktJvMWgj6asykEksH9tRhZf
33TDeEo=
-----END CERTIFICATE-----
";

    /// A self-signed EC certificate without subject alternative names.
    pub(crate) const ROOT: &str = "-----BEGIN CERTIFICATE-----
MIIBsDCCAVWgAwIBAgIUTKHI/05TxcvxIm9iMnSVofXXtm8wCgYIKoZIzj0EAwIw
LTEWMBQGA1UEAwwNSW50ZXJuYWwgUm9vdDETMBEGA1UECgwKRXhhbXBsZSBDQTAe
Fw0yNjExMTMwODQwMzhaFw0zNjExMTAwODQwMzhaMC0xFjAUBgNVBAMMDUludGVy
bmFsIFJvb3QxEzARBgNVBAoMCkV4YW1wbGUgQ0EwWTATBgcqhkjOPQIBBggqhkjO
PQMBBwNCAAQCJxUURw6mzhxRreo4bQ5Bn++wRPXctGBPl04EQ1FIAa5zjlZh+6a1
L4KjZEFYOtUl6eVAzULUWjykC3pXYvBvo1MwUTAdBgNVHQ4EFgQUMtr9lvxSnBMy
/bBltMNaI35vZF4wHwYDVR0jBBgwFoAUMtr9lvxSnBMy/bBltMNaI35vZF4wDwYD
VR0TAQH/BAUwAwEB/zAKBggqhkjOPQQDAgNJADBGAiEA+lDqTDpwl6WirsdUhxE2
7JrTSaex1GvtrtnHG7wpKZ4CIQCL4xJpxnCSfMoSDn0/djh+LKWgGjyLM7J15sqW
MxaKHQ==
-----END CERTIFICATE-----
";

    /// A made-up key block: not a key at all, only a marker that must never reach an item.
    pub(crate) const FAKE_KEY: &str = "-----BEGIN PRIVATE KEY-----
TUFERVVQS0VZTUFURVJJQUxfTk9UX0FfUkVBTF9LRVlfMDAwMDAwMDAwMDAwMDAw
MDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMA==
-----END PRIVATE KEY-----
";

    /// A marker unique to [`FAKE_KEY`].
    pub(crate) const FAKE_KEY_MARKER: &str = "TUFERVVQS0VZTUFURVJJQUxf";

    /// A fresh fixture directory.
    pub(crate) fn fixture(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ever-one-probe-web-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Writes `text` at the host path `path` under `root`.
    pub(crate) fn put(root: &std::path::Path, path: &str, text: &str) {
        let file = root.join(path.trim_start_matches('/'));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    #[test]
    fn times_are_rfc3339_utc() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_802_338_200), "2027-02-11T09:30:00Z");
        assert_eq!(rfc3339(-1), "1969-12-31T23:59:59Z");
        assert_eq!(rfc3339(253_402_300_799), "9999-12-31T23:59:59Z");
    }

    #[test]
    fn a_pem_text_yields_only_its_certificate_blocks() {
        let text = format!("{FAKE_KEY}\r\n{SHOP}\r\n{API}").replace('\n', "\r\n");
        let blocks = pem_certificates(&text);
        assert_eq!(blocks.len(), 2, "the key block is not decoded");
        let first = parse_certificate(&blocks[0]).unwrap();
        assert_eq!(first.common_name.as_deref(), Some("shop.example"));
        // A block that never ends does not swallow the certificate after it, and a key block
        // inside a certificate block ends it unread.
        let broken = format!("-----BEGIN CERTIFICATE-----\nAAAA\n{ROOT}");
        assert_eq!(pem_certificates(&broken).len(), 1);
        let nested =
            format!("-----BEGIN CERTIFICATE-----\nAAAA\n{FAKE_KEY}-----END CERTIFICATE-----\n");
        assert_eq!(pem_certificates(&nested), [] as [Vec<u8>; 0]);
        assert_eq!(pem_certificates("no pem here"), [] as [Vec<u8>; 0]);
    }

    #[test]
    fn a_certificate_tells_its_names_issuer_dates_and_key() {
        let shop = parse_certificate(&pem_certificates(SHOP)[0]).unwrap();
        assert_eq!(shop.dns, vec!["shop.example", "www.shop.example"]);
        assert_eq!(shop.issuer.as_deref(), Some("Example Org"));
        assert_eq!(rfc3339(shop.not_before), "2026-11-13T08:40:38Z");
        assert_eq!(rfc3339(shop.not_after), "2036-11-10T08:40:38Z");
        assert!(shop.self_signed);
        assert_eq!((shop.key_type, shop.key_bits), (Some("rsa"), Some(2048)));
        assert_eq!(shop.serial, "64244cd1f19b6307ca6bb0cb6d4faa58c860573c");

        let api = parse_certificate(&pem_certificates(API)[0]).unwrap();
        assert_eq!(api.dns, vec!["api.example", "admin.api.example"]);
        assert_eq!(api.issuer.as_deref(), Some("Example CA"));
        assert!(!api.self_signed);
        assert_eq!((api.key_type, api.key_bits), (Some("ec"), Some(256)));

        let root = parse_certificate(&pem_certificates(ROOT)[0]).unwrap();
        assert_eq!(root.dns, [] as [String; 0]);
        assert_eq!(root.common_name.as_deref(), Some("Internal Root"));
        assert!(root.self_signed);
        assert!(parse_certificate(b"not der").is_none());
    }

    #[test]
    fn a_certificate_item_carries_the_facts() {
        let root = fixture("cert-item");
        put(&root, "/etc/ssl/api.pem", API);
        put(&root, "/etc/ssl/root.crt", ROOT);
        let host = Host::at(&root);
        let api = certificate_item(&host, "/etc/ssl/api.pem").unwrap();
        assert_eq!(api.key, "certificate:/etc/ssl/api.pem");
        assert_eq!(api.name, "api.example", "the first DNS name");
        assert_eq!(
            api.attrs["names"],
            serde_json::json!(["admin.api.example", "api.example"]),
            "sorted"
        );
        assert_eq!(api.attrs["issuer"], "Example CA");
        assert_eq!(api.attrs["not_before"], "2026-11-13T08:40:38Z");
        assert_eq!(api.attrs["not_after"], "2036-11-10T08:40:38Z");
        assert_eq!(api.attrs["self_signed"], false);
        assert_eq!(api.attrs["path"], "/etc/ssl/api.pem");
        assert_eq!(api.attrs["key_type"], "ec");
        assert!(!api.attrs.contains_key("renewal"));
        let ca = certificate_item(&host, "/etc/ssl/root.crt").unwrap();
        assert_eq!(ca.name, "Internal Root");
        assert_eq!(ca.attrs["names"], serde_json::json!(["Internal Root"]));
        assert_eq!(ca.attrs["self_signed"], true);
        assert!(certificate_item(&host, "/etc/ssl/missing.pem").is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_private_key_file_is_never_read() {
        let root = fixture("cert-privkey");
        // Each file holds a real certificate, so only the name can be why it is refused.
        for path in [
            "/etc/letsencrypt/live/shop.example/privkey.pem",
            "/etc/ssl/private/shop.key",
            "/etc/ssl/private/SHOP.KEY",
            "/etc/letsencrypt/live/shop.example/cert.pem",
        ] {
            put(&root, path, SHOP);
        }
        let host = Host::at(&root);
        assert!(
            certificate_item(&host, "/etc/letsencrypt/live/shop.example/privkey.pem").is_none()
        );
        assert!(certificate_item(&host, "/etc/ssl/private/shop.key").is_none());
        assert!(certificate_item(&host, "/etc/ssl/private/SHOP.KEY").is_none());
        // Control: the same bytes under a certificate's name are read.
        assert!(certificate_item(&host, "/etc/letsencrypt/live/shop.example/cert.pem").is_some());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_key_block_inside_fullchain_never_reaches_an_item() {
        let root = fixture("cert-fullchain-key");
        put(
            &root,
            "/etc/letsencrypt/live/shop.example/fullchain.pem",
            &format!("{FAKE_KEY}{SHOP}{API}"),
        );
        let host = Host::at(&root);
        let item =
            certificate_item(&host, "/etc/letsencrypt/live/shop.example/fullchain.pem").unwrap();
        let wire = serde_json::to_string(&item).unwrap();
        assert!(!wire.contains(FAKE_KEY_MARKER), "{wire}");
        assert!(!wire.contains("PRIVATE"), "{wire}");
        // Control: the certificate after the key block is the one reported.
        assert!(wire.contains("www.shop.example"), "{wire}");
        assert_eq!(item.name, "shop.example");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn the_probe_reports_each_certbot_lineage() {
        let root = fixture("cert-probe");
        put(
            &root,
            "/etc/letsencrypt/live/README",
            "do not move these files",
        );
        put(&root, "/etc/letsencrypt/live/shop.example/cert.pem", SHOP);
        put(
            &root,
            "/etc/letsencrypt/live/shop.example/privkey.pem",
            FAKE_KEY,
        );
        put(
            &root,
            "/etc/letsencrypt/renewal/shop.example.conf",
            "version = 2.11.0\n",
        );
        put(
            &root,
            "/etc/letsencrypt/live/api.example/fullchain.pem",
            &format!("{API}{ROOT}"),
        );
        let host = Host::at(&root);
        let items = Certificates.scan(&host).await.unwrap();
        let keys: Vec<&str> = items.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "certificate:/etc/letsencrypt/live/api.example/fullchain.pem",
                "certificate:/etc/letsencrypt/live/shop.example/cert.pem",
            ]
        );
        assert_eq!(
            items[0].name, "api.example",
            "the first block of fullchain.pem"
        );
        assert!(!items[0].attrs.contains_key("renewal"));
        assert_eq!(items[1].attrs["renewal"], "certbot");
        assert_eq!(items[1].probe, "certificates");
        for item in &items {
            let wire = serde_json::to_string(item).unwrap();
            assert!(!wire.contains(FAKE_KEY_MARKER));
        }
        assert!(
            Certificates
                .scan(&Host::at(root.join("nothing")))
                .await
                .is_err()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn certbot_links_into_the_archive_resolve_inside_the_root() {
        let root = fixture("cert-links");
        put(
            &root,
            "/etc/letsencrypt/archive/shop.example/cert1.pem",
            SHOP,
        );
        std::fs::create_dir_all(root.join("etc/letsencrypt/live/shop.example")).unwrap();
        std::os::unix::fs::symlink(
            "../../archive/shop.example/cert1.pem",
            root.join("etc/letsencrypt/live/shop.example/cert.pem"),
        )
        .unwrap();
        let items = Certificates.scan(&Host::at(&root)).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "shop.example");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
