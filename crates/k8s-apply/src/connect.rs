//! The two connections every user of this crate shares (as `hosting` and `runner-k8s` each read
//! them before): the pod's own service account when Ever One runs in a cluster, or a configured
//! API server with its token and CA in the environment.
//!
//! This module reads files and is handed the environment by its caller (a plugin reads only the
//! variables its manifest declares); it never builds an HTTP client. The caller adds
//! [`Connection::roots`] to the client it builds.

use std::path::Path;

/// Where a pod finds its service account.
pub const SERVICE_ACCOUNT_DIR: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

/// The variable holding the bearer token of a configured API server.
pub const TOKEN_ENV: &str = "ONE_K8S_TOKEN";

/// The variable holding the CA (PEM) of a configured API server the public roots do not cover.
pub const CA_ENV: &str = "ONE_K8S_CA_CERT";

/// The line every PEM certificate starts with.
const PEM_CERTIFICATE: &str = "-----BEGIN CERTIFICATE-----";

/// A cluster's CA certificates (PEM, one or a bundle) to trust beside the public roots, read from
/// `source`, which the error names. An empty or unreadable one is refused, so a wrong setting
/// fails at start, not at the first request.
///
/// # Errors
/// What is wrong with the PEM, naming `source`.
pub fn cluster_ca(pem: &[u8], source: &str) -> Result<Vec<reqwest::Certificate>, String> {
    let refused = || format!("{source} is not a PEM certificate");
    if !String::from_utf8_lossy(pem).contains(PEM_CERTIFICATE) {
        return Err(refused());
    }
    let certs = reqwest::Certificate::from_pem_bundle(pem).map_err(|e| format!("{source}: {e}"))?;
    if certs.is_empty() {
        return Err(refused());
    }
    Ok(certs)
}

/// How to reach an API server.
#[derive(Debug, Clone)]
pub struct Connection {
    /// The API server's base URL.
    pub api: String,
    /// The bearer token (empty when a configured API server has none in the environment).
    pub token: String,
    /// The CA certificates to trust beside the public roots.
    pub roots: Vec<reqwest::Certificate>,
    /// The pod's own namespace, when the connection is the service account's.
    pub namespace: Option<String>,
    /// Whether this is the pod's own service account.
    pub in_cluster: bool,
    /// [`CA_ENV`] is set but was not used: it applies only to a configured API server (in a
    /// cluster the service account's `ca.crt` is trusted). The caller says so in its log.
    pub ca_env_ignored: bool,
}

/// The connection for `api_server` when one is configured, else the pod's service account, else
/// `None` (not in a cluster and nothing configured: the caller stays dormant). `env` reads one
/// environment variable.
///
/// # Errors
/// A CA that is not a PEM certificate, or a service account that cannot be read.
pub fn resolve(
    api_server: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<Connection>, String> {
    resolve_in(Path::new(SERVICE_ACCOUNT_DIR), api_server, env)
}

/// [`resolve`] with the service account read from `dir`.
///
/// # Errors
/// As [`resolve`].
pub fn resolve_in(
    dir: &Path,
    api_server: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<Connection>, String> {
    if let Some(api) = api_server {
        let roots = match env(CA_ENV) {
            Some(pem) if !pem.trim().is_empty() => cluster_ca(pem.as_bytes(), CA_ENV)?,
            _ => Vec::new(),
        };
        return Ok(Some(Connection {
            api: api.to_owned(),
            token: env(TOKEN_ENV).unwrap_or_default(),
            roots,
            namespace: None,
            in_cluster: false,
            ca_env_ignored: false,
        }));
    }
    if !dir.join("token").exists() {
        return Ok(None);
    }
    let token = std::fs::read_to_string(dir.join("token")).map_err(|e| e.to_string())?;
    let ca = std::fs::read(dir.join("ca.crt")).map_err(|e| e.to_string())?;
    let roots = cluster_ca(&ca, "the service account's ca.crt")?;
    let namespace = std::fs::read_to_string(dir.join("namespace"))
        .ok()
        .map(|n| n.trim().to_owned());
    let host =
        env("KUBERNETES_SERVICE_HOST").unwrap_or_else(|| "kubernetes.default.svc".to_owned());
    let port = env("KUBERNETES_SERVICE_PORT").unwrap_or_else(|| "443".to_owned());
    Ok(Some(Connection {
        api: format!("https://{host}:{port}"),
        token: token.trim().to_owned(),
        roots,
        namespace,
        in_cluster: true,
        ca_env_ignored: env(CA_ENV).is_some(),
    }))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{CA_ENV, TOKEN_ENV, cluster_ca, resolve_in};

    /// A throwaway self-signed certificate, for parsing only.
    const TEST_CA: &str = "-----BEGIN CERTIFICATE-----\nMIIBjDCCATOgAwIBAgIUCqPnNtk2HVfju7kgcopfbZimGAUwCgYIKoZIzj0EAwIw\nGzEZMBcGA1UEAwwQY2xvYy1vbmUtdGVzdC1jYTAgFw0yNjEwMjMwNDA5MjJaGA8y\nMTI2MDkyOTA0MDkyMlowGzEZMBcGA1UEAwwQY2xvYy1vbmUtdGVzdC1jYTBZMBMG\nByqGSM49AgEGCCqGSM49AwEHA0IABMihxxffxs6zyJbsG446zPSmUlb5wuKvnvjz\noUdil5ZICEvCkxD/IVn4/x3HWp9vSqt2BW1dEwQ60PASG3GY21mjUzBRMB0GA1Ud\nDgQWBBTv2xDxrQTYrinJzLT/XfkA9HQKHDAfBgNVHSMEGDAWgBTv2xDxrQTYrinJ\nzLT/XfkA9HQKHDAPBgNVHRMBAf8EBTADAQH/MAoGCCqGSM49BAMCA0cAMEQCIDKc\npv9SVlC+aGVpSzwxbM39rOHJqMJPzObMIHqW4XWPAiBPOzq6TsDrkp1629JorkfN\nWALuuE08a02WADS06cTIXg==\n-----END CERTIFICATE-----\n";

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ever-one-k8s-apply-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_cluster_ca_must_be_a_pem_certificate() {
        let error = cluster_ca(b"", CA_ENV).unwrap_err();
        assert!(error.contains(CA_ENV), "{error}");
        assert!(cluster_ca(b"not a certificate", CA_ENV).is_err());
        assert_eq!(cluster_ca(TEST_CA.as_bytes(), "x").unwrap().len(), 1);
        let bundle = format!("{TEST_CA}{TEST_CA}");
        assert_eq!(cluster_ca(bundle.as_bytes(), "x").unwrap().len(), 2);
    }

    #[test]
    fn a_configured_api_server_takes_its_token_and_ca_from_the_environment() {
        let nowhere = scratch("configured");
        let env = |name: &str| match name {
            TOKEN_ENV => Some("tok".to_owned()),
            CA_ENV => Some(TEST_CA.to_owned()),
            _ => None,
        };
        let c = resolve_in(&nowhere, Some("https://k.example:6443"), &env)
            .unwrap()
            .unwrap();
        assert_eq!(
            (c.api.as_str(), c.token.as_str()),
            ("https://k.example:6443", "tok")
        );
        assert_eq!(c.roots.len(), 1);
        assert!(!c.in_cluster && !c.ca_env_ignored && c.namespace.is_none());

        // No token and a blank CA: an empty token, the public roots only.
        let bare = resolve_in(&nowhere, Some("http://127.0.0.1:1"), &|name: &str| {
            (name == CA_ENV).then(|| "  ".to_owned())
        })
        .unwrap()
        .unwrap();
        assert!(bare.token.is_empty() && bare.roots.is_empty());

        // A CA that is not PEM fails at start.
        let bad = resolve_in(&nowhere, Some("https://k"), &|name: &str| {
            (name == CA_ENV).then(|| "nonsense".to_owned())
        });
        assert!(bad.unwrap_err().contains(CA_ENV));
    }

    #[test]
    fn outside_a_cluster_with_nothing_configured_there_is_no_connection() {
        let empty = scratch("dormant");
        assert!(resolve_in(&empty, None, &|_: &str| None).unwrap().is_none());
    }

    #[test]
    fn in_a_cluster_the_service_account_is_the_connection() {
        let dir = scratch("in-cluster");
        std::fs::write(dir.join("token"), "sa-token\n").unwrap();
        std::fs::write(dir.join("ca.crt"), TEST_CA).unwrap();
        std::fs::write(dir.join("namespace"), "ever-one\n").unwrap();
        let env = |name: &str| match name {
            "KUBERNETES_SERVICE_HOST" => Some("10.0.0.1".to_owned()),
            CA_ENV => Some(TEST_CA.to_owned()),
            _ => None,
        };
        let c = resolve_in(&dir, None, &env).unwrap().unwrap();
        assert_eq!(c.api, "https://10.0.0.1:443");
        assert_eq!(c.token, "sa-token");
        assert_eq!(c.namespace.as_deref(), Some("ever-one"));
        assert!(c.in_cluster);
        assert!(
            c.ca_env_ignored,
            "the environment's CA is not used in a cluster"
        );
        assert_eq!(c.roots.len(), 1);

        let plain = resolve_in(&dir, None, &|_: &str| None).unwrap().unwrap();
        assert_eq!(plain.api, "https://kubernetes.default.svc:443");
        assert!(!plain.ca_env_ignored);

        // A service account without its CA cannot be used.
        std::fs::remove_file(dir.join("ca.crt")).unwrap();
        assert!(resolve_in(&dir, None, &|_: &str| None).is_err());
    }
}
