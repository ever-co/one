//! How Ever One reaches an attached cluster in token mode (spec 028 / H07 decision 6).
//!
//! A kubeconfig is hardened ([`ever_one_k8s_apply::kubeconfig::parse_hardened`]); its API server
//! name is resolved **once**, at attach, and every later call goes to that address
//! ([`Pinned::ip`]): a name that is rebound later cannot redirect Ever One. A private, loopback,
//! link-local or CGNAT address is refused unless the installation allows private API servers
//! (`allow_private_api_servers`, for a self-hosted installation next to its clusters).

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use ever_one_core::OneError;
use ever_one_k8s_apply::Client;
use ever_one_k8s_apply::kubeconfig::{Access, Credential};

use crate::Deps;
use crate::store::Cluster;

/// How long connecting to an API server may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// A hardened access with its address pinned.
#[derive(Debug, Clone)]
pub(crate) struct Pinned {
    pub(crate) server: String,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) ip: IpAddr,
    pub(crate) tls_server_name: Option<String>,
    pub(crate) ca_pem: Option<String>,
}

/// The credential as it is stored (sealed): a token, or a certificate and its key, one JSON
/// document.
pub(crate) fn stored_credential(credential: &Credential) -> (String, String) {
    match credential {
        Credential::Token(token) => (
            "token".to_owned(),
            serde_json::json!({ "token": token }).to_string(),
        ),
        Credential::ClientCertificate {
            certificate_pem,
            key_pem,
        } => (
            "client-certificate".to_owned(),
            serde_json::json!({ "certificate": certificate_pem, "key": key_pem }).to_string(),
        ),
    }
}

/// Resolves `access`'s host once and pins the first address the installation may reach.
///
/// # Errors
/// `network-refused` when the host resolves only to addresses the installation may not reach;
/// `unreachable` when it does not resolve.
pub(crate) async fn pin(access: &Access, allow_private: bool) -> Result<Pinned, OneError> {
    let addresses: Vec<IpAddr> = match access.host.parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => tokio::net::lookup_host((access.host.as_str(), access.port))
            .await
            .map_err(|_| {
                OneError::invalid(format!(
                    "unreachable: the API server's name `{}` does not resolve",
                    access.host
                ))
            })?
            .map(|a| a.ip())
            .collect(),
    };
    let ip = addresses
        .iter()
        .copied()
        // With `allow_private` too, never a link-local or cloud metadata address.
        .find(|ip| !ever_one_outbound::public::is_barred(*ip, allow_private))
        .ok_or_else(|| {
            OneError::invalid(
                "network-refused: the API server's address is private, loopback, link-local, shared or a cloud metadata address; this installation only reaches public API servers",
            )
        })?;
    Ok(Pinned {
        server: access.server.clone(),
        host: access.host.clone(),
        port: access.port,
        ip,
        tls_server_name: access.tls_server_name.clone(),
        ca_pem: access.ca_pem.clone(),
    })
}

/// The HTTP client for one cluster: its CA only (the public roots only when it names none), its
/// pinned address, no proxy, no redirect, bounded time; with the client certificate when that is
/// the credential.
fn http(
    pinned: &Pinned,
    credential: Option<&Credential>,
    timeout: Duration,
) -> Result<(reqwest::Client, String), OneError> {
    // The host the request is made to: the certificate's name when the kubeconfig names one
    // (`tls-server-name`), else the server's own host. Either is pinned to the address. The
    // reader takes only a clean DNS name; a cluster kept before it did is refused here, since
    // anything else would send the request past the pin.
    let name = match pinned.tls_server_name.as_deref() {
        Some(name) if !ever_one_k8s_apply::kubeconfig::is_dns_name(name) => {
            return Err(OneError::invalid(format!(
                "refused-kubeconfig: {}; replace the cluster's kubeconfig",
                ever_one_k8s_apply::kubeconfig::Refusal::TlsServerName(name.to_owned())
            )));
        }
        Some(name) => name,
        None => &pinned.host,
    };
    let host_part = if name.contains(':') {
        format!("[{name}]")
    } else {
        name.to_owned()
    };
    let path = pinned
        .server
        .split_once("://")
        .and_then(|(_, rest)| rest.find('/').map(|i| rest[i..].to_owned()))
        .unwrap_or_default();
    let base = format!("https://{host_part}:{}{path}", pinned.port);
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(timeout)
        .https_only(true);
    if name.parse::<IpAddr>().is_err() {
        builder = builder.resolve(name, SocketAddr::new(pinned.ip, pinned.port));
    }
    if let Some(pem) = &pinned.ca_pem {
        builder = builder.tls_built_in_root_certs(false);
        for cert in ever_one_k8s_apply::connect::cluster_ca(pem.as_bytes(), "the cluster's CA")
            .map_err(OneError::invalid)?
        {
            builder = builder.add_root_certificate(cert);
        }
    }
    if let Some(Credential::ClientCertificate {
        certificate_pem,
        key_pem,
    }) = credential
    {
        let identity =
            reqwest::Identity::from_pem(format!("{certificate_pem}\n{key_pem}").as_bytes())
                .map_err(|_| {
                    OneError::invalid(
                        "invalid-credential: the client certificate or its key is not usable",
                    )
                })?;
        builder = builder.identity(identity);
    }
    let client = builder.build().map_err(OneError::internal)?;
    Ok((client, base))
}

/// A client for a hardened, pinned access.
///
/// # Errors
/// A CA or a client certificate that cannot be used.
pub(crate) fn client(
    pinned: &Pinned,
    credential: &Credential,
    timeout: Duration,
) -> Result<Client, OneError> {
    let (http, base) = http(pinned, Some(credential), timeout)?;
    let token = match credential {
        Credential::Token(token) => token.clone(),
        Credential::ClientCertificate { .. } => String::new(),
    };
    let name = pinned
        .tls_server_name
        .clone()
        .unwrap_or_else(|| pinned.host.clone());
    let path = pinned
        .server
        .split_once("://")
        .and_then(|(_, rest)| {
            rest.find('/')
                .map(|i| rest[i..].trim_end_matches('/').to_owned())
        })
        .unwrap_or_default();
    let identity = match credential {
        Credential::ClientCertificate {
            certificate_pem,
            key_pem,
        } => Some((certificate_pem.as_str(), key_pem.as_str())),
        Credential::Token(_) => None,
    };
    let streams = ever_one_k8s_apply::stream::StreamConfig::from_pem(
        SocketAddr::new(pinned.ip, pinned.port),
        name,
        path,
        pinned.ca_pem.as_deref(),
        identity,
        token.clone(),
    )
    .map_err(OneError::invalid)?;
    Ok(Client::new(http, base, token).with_streams(streams))
}

/// The client for a stored cluster.
///
/// # Errors
/// A credential that no longer opens; a cluster without the facts of its mode.
pub(crate) fn for_cluster(deps: &Deps, cluster: &Cluster) -> Result<Client, OneError> {
    if cluster.mode != "token" {
        return Err(OneError::NotConfigured(format!(
            "unsupported-mode: `{}` clusters are not reachable in this build",
            cluster.mode
        )));
    }
    let incomplete = || OneError::internal("a token-mode cluster row without its address");
    let pinned = Pinned {
        server: cluster.api_server.clone().ok_or_else(incomplete)?,
        host: cluster.api_host.clone().ok_or_else(incomplete)?,
        port: cluster
            .api_port
            .and_then(|p| u16::try_from(p).ok())
            .ok_or_else(incomplete)?,
        ip: cluster
            .api_ip
            .as_deref()
            .and_then(|ip| ip.parse().ok())
            .ok_or_else(incomplete)?,
        tls_server_name: cluster.tls_server_name.clone(),
        ca_pem: cluster.ca_pem.clone(),
    };
    let stored = cluster.credential(deps)?.ok_or_else(incomplete)?;
    let doc: serde_json::Value = serde_json::from_str(&stored).map_err(|_| incomplete())?;
    let credential = match cluster.credential_kind.as_deref() {
        Some("client-certificate") => Credential::ClientCertificate {
            certificate_pem: doc["certificate"].as_str().unwrap_or_default().to_owned(),
            key_pem: doc["key"].as_str().unwrap_or_default().to_owned(),
        },
        _ => Credential::Token(doc["token"].as_str().unwrap_or_default().to_owned()),
    };
    client(&pinned, &credential, deps.settings.timeout())
}

/// How `cluster`'s routes get TLS (decision 16): its mode, its named `ClusterIssuer`, whether
/// cert-manager runs there, and the installation's ACME directory.
pub(crate) fn tls_of(
    mode: &str,
    cluster_issuer: Option<&str>,
    cert_manager: bool,
    acme: Option<&crate::AcmeSettings>,
) -> ever_one_k8s_render::tls::Tls {
    use ever_one_k8s_render::tls::{Acme, Tls};
    match mode {
        "upstream-terminated" => Tls::UpstreamTerminated,
        "custom-only" => Tls::Refused(
            "the cluster uses only uploaded certificates (`tls_mode` custom-only) and none can be uploaded in this build: set `tls_mode` to `cert-manager` or `upstream-terminated`".to_owned(),
        ),
        _ if !cert_manager => Tls::Refused(
            "cert-manager does not run on the cluster: install it (discovery finds it within ten minutes), or set the cluster's `tls_mode` to `upstream-terminated`".to_owned(),
        ),
        _ => match (cluster_issuer, acme) {
            (Some(issuer), _) => Tls::ClusterIssuer(issuer.to_owned()),
            (None, Some(acme)) => Tls::NamespaceAcme(Acme {
                server: acme.server.clone(),
                email: acme.email.clone(),
                ca_pem: acme.ca_pem.clone(),
            }),
            (None, None) => Tls::default(),
        },
    }
}

/// The namespaces a cluster's route controller runs in: the cluster's list, else the named
/// Gateway's namespace when routes attach to a Gateway, else none.
pub(crate) fn ingress_namespaces(
    listed: &[String],
    route_api: &ever_one_k8s_render::routes::RouteApi,
) -> Vec<String> {
    match route_api {
        _ if !listed.is_empty() => listed.to_vec(),
        ever_one_k8s_render::routes::RouteApi::Gateway { namespace, .. } => vec![namespace.clone()],
        _ => Vec::new(),
    }
}

/// The orphans on `cluster` (decision 23), through the adapter.
///
/// # Errors
/// The cluster is not active or could not be read.
pub(crate) async fn orphans(
    deps: &Deps,
    cluster: &crate::store::Cluster,
) -> Result<Vec<crate::adapter::Orphan>, ever_one_core::OneError> {
    use ever_one_deploy_api::workload_target::{TargetKind, TargetRow};
    let cell = std::sync::OnceLock::new();
    let _ = cell.set(deps.clone());
    let adapter = crate::adapter::KubernetesTarget::new(std::sync::Arc::new(Attached(
        std::sync::Arc::new(cell),
    )));
    let row = TargetRow::new(&cluster.target_id, TargetKind::Kubernetes, &cluster.name);
    adapter
        .orphans(&row)
        .await
        .map_err(ever_one_core::OneError::from)
}

/// What `workload` becomes on `cluster` for `subject` (the render preview), through the adapter.
///
/// # Errors
/// The cluster is not active; the render refuses part of the workload.
pub(crate) async fn preview(
    deps: &Deps,
    cluster: &crate::store::Cluster,
    subject: &ever_one_deploy_api::workload_target::Subject,
    workload: &ever_one_deploy_api::workload::Workload,
) -> Result<(String, ever_one_k8s_render::objects::ObjectSet), ever_one_core::OneError> {
    use ever_one_deploy_api::workload_target::{TargetKind, TargetRow};
    let cell = std::sync::OnceLock::new();
    let _ = cell.set(deps.clone());
    let adapter = crate::adapter::KubernetesTarget::new(std::sync::Arc::new(Attached(
        std::sync::Arc::new(cell),
    )));
    let row = TargetRow::new(&cluster.target_id, TargetKind::Kubernetes, &cluster.name);
    adapter
        .preview(&row, subject, workload)
        .await
        .map_err(ever_one_core::OneError::from)
}

/// The adapter's way to an attached cluster: the cluster's row, by the target's id.
pub(crate) struct Attached(pub(crate) std::sync::Arc<std::sync::OnceLock<Deps>>);

/// The attached clusters' clients for other plugins (spec 032 / H11: `builder-kubernetes`), by
/// target id: an active cluster's client, its credential never handed over.
#[async_trait::async_trait]
impl ever_one_k8s_apply::attached::ClusterClients for Attached {
    async fn client(&self, target: &str) -> Result<Client, String> {
        let deps = self.0.get().ok_or("the kubernetes plugin is not started")?;
        let cluster = crate::store::by_target(&deps.pool, target)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no cluster is attached as target `{target}`"))?;
        if cluster.state != "active" {
            return Err(format!(
                "the cluster `{}` is not active yet ({})",
                cluster.name, cluster.state
            ));
        }
        for_cluster(deps, &cluster).map_err(|e| e.to_string())
    }
}

#[async_trait::async_trait]
impl crate::adapter::Connector for Attached {
    async fn prepared(
        &self,
        target: &ever_one_deploy_api::workload_target::TargetRow,
    ) -> Result<Option<Vec<String>>, ever_one_deploy_api::workload_target::TargetError> {
        use ever_one_deploy_api::workload_target::TargetError;
        let deps = self
            .0
            .get()
            .ok_or_else(|| TargetError::Transient("the kubernetes plugin is not started".into()))?;
        let cluster = crate::store::by_target(&deps.pool, &target.id)
            .await
            .map_err(|e| TargetError::Transient(e.to_string()))?;
        Ok(cluster.map(|c| {
            if c.namespace_scope == "precreated" {
                c.precreated_namespaces
            } else {
                Vec::new()
            }
        }))
    }

    async fn connect(
        &self,
        target: &ever_one_deploy_api::workload_target::TargetRow,
    ) -> Result<crate::adapter::Connected, ever_one_deploy_api::workload_target::TargetError> {
        use ever_one_deploy_api::workload_target::TargetError;
        let deps = self
            .0
            .get()
            .ok_or_else(|| TargetError::Transient("the kubernetes plugin is not started".into()))?;
        let cluster = crate::store::by_target(&deps.pool, &target.id)
            .await
            .map_err(|e| TargetError::Transient(e.to_string()))?
            .ok_or_else(|| {
                TargetError::Invalid(format!("no cluster is attached as target `{}`", target.id))
            })?;
        if cluster.state != "active" {
            return Err(TargetError::Unreachable(format!(
                "the cluster `{}` is not active yet ({})",
                cluster.name, cluster.state
            )));
        }
        let client =
            for_cluster(deps, &cluster).map_err(|e| TargetError::Invalid(e.to_string()))?;
        let facts = cluster.facts().unwrap_or_default();
        let route_api = facts.routes(
            cluster.route_api.as_deref(),
            cluster.gateway_ref.as_deref(),
            cluster.ingress_class.as_deref(),
        );
        Ok(crate::adapter::Connected {
            client,
            settings: crate::adapter::ClusterSettings {
                precreated: if cluster.namespace_scope == "precreated" {
                    cluster.precreated_namespaces.clone()
                } else {
                    Vec::new()
                },
                limit_range: cluster.limit_range_enabled,
                quota: cluster.quota_enabled,
                egress_allow: cluster.egress_allow.clone(),
                node_selector: cluster.node_selector.clone(),
                tolerations: cluster.tolerations.clone(),
                ingress_namespaces: ingress_namespaces(&cluster.ingress_namespaces, &route_api),
                route_api,
                tls: tls_of(
                    &cluster.tls_mode,
                    cluster.cluster_issuer.as_deref(),
                    facts.operators.iter().any(|o| o == "cert-manager"),
                    deps.settings.acme.as_ref(),
                ),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use ever_one_k8s_apply::kubeconfig::{Access, Credential};

    use super::{http, pin, stored_credential};

    fn access(host: &str) -> Access {
        Access {
            context: "c".into(),
            server: format!("https://{host}:6443"),
            host: host.into(),
            port: 6443,
            ca_pem: None,
            tls_server_name: None,
            credential: Credential::Token("t".into()),
            namespace: None,
        }
    }

    #[tokio::test]
    async fn a_private_api_server_is_refused_unless_the_installation_allows_it() {
        for host in ["127.0.0.1", "10.1.2.3", "192.168.1.200", "100.64.0.1"] {
            let refused = pin(&access(host), false).await.unwrap_err();
            assert!(
                refused.to_string().contains("network-refused"),
                "{host}: {refused}"
            );
            // The control: the same address with private API servers allowed.
            assert_eq!(pin(&access(host), true).await.unwrap().ip.to_string(), host);
        }
        // A link-local or cloud metadata address is refused even when private
        // API servers are allowed.
        for host in [
            "169.254.169.254",
            "fd00:ec2::254",
            "100.100.100.200",
            "::ffff:169.254.169.254",
        ] {
            for allow_private in [false, true] {
                let refused = pin(&access(host), allow_private).await.unwrap_err();
                assert!(
                    refused.to_string().contains("network-refused"),
                    "{host}, allow_private {allow_private}: {refused}"
                );
            }
        }
        let public = pin(&access("203.0.113.9"), false).await;
        // 203.0.113.0/24 is documentation space, which the rules reserve as well.
        assert!(public.is_err());
        assert_eq!(
            pin(&access("8.8.8.8"), false).await.unwrap().ip.to_string(),
            "8.8.8.8"
        );
    }

    /// Decision 16: the mode, the named issuer, cert-manager's presence and the ACME directory
    /// decide a cluster's TLS; every refusal says how to fix it.
    /// Decision 12: traffic into workloads comes from the route controller's namespaces; a
    /// Gateway's namespace is the default when routes attach to one.
    #[test]
    fn the_route_controllers_namespaces_default_to_the_gateways() {
        use ever_one_k8s_render::routes::RouteApi;
        let gateway = RouteApi::Gateway {
            namespace: "edge".into(),
            name: "public".into(),
        };
        let ingress = RouteApi::Ingress {
            class: None,
            nginx: true,
        };
        assert_eq!(super::ingress_namespaces(&[], &gateway), ["edge"]);
        assert_eq!(
            super::ingress_namespaces(&[], &ingress),
            Vec::<String>::new()
        );
        let listed = vec!["ingress-nginx".to_owned()];
        assert_eq!(super::ingress_namespaces(&listed, &ingress), listed);
        assert_eq!(
            super::ingress_namespaces(&listed, &gateway),
            listed,
            "the list wins"
        );
    }

    #[test]
    fn a_clusters_tls_follows_its_mode_and_what_runs_there() {
        use ever_one_k8s_render::tls::Tls;
        let acme = crate::AcmeSettings {
            server: "https://acme.test/dir".into(),
            email: "ops@acme.test".into(),
            ca_pem: None,
        };
        assert_eq!(
            super::tls_of("upstream-terminated", None, false, None),
            Tls::UpstreamTerminated
        );
        assert_eq!(
            super::tls_of("cert-manager", Some("le"), true, Some(&acme)),
            Tls::ClusterIssuer("le".into()),
            "the cluster's own issuer wins"
        );
        assert!(matches!(
            super::tls_of("cert-manager", None, true, Some(&acme)),
            Tls::NamespaceAcme(_)
        ));
        assert_eq!(
            super::tls_of("cert-manager", None, true, None),
            Tls::default()
        );
        let Tls::Refused(why) = super::tls_of("cert-manager", Some("le"), false, Some(&acme))
        else {
            panic!("no cert-manager, no certificate");
        };
        assert!(why.contains("install it"), "{why}");
        let Tls::Refused(why) = super::tls_of("custom-only", Some("le"), true, None) else {
            panic!("custom-only issues nothing");
        };
        assert!(why.contains("custom-only"), "{why}");
    }

    #[test]
    fn the_request_goes_to_the_certificates_name_pinned_to_the_address() {
        let mut pinned = super::Pinned {
            server: "https://k.example.com:6443/prefix".into(),
            host: "k.example.com".into(),
            port: 6443,
            ip: "203.0.113.7".parse().unwrap(),
            tls_server_name: None,
            ca_pem: None,
        };
        let (_, base) = http(&pinned, None, std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(base, "https://k.example.com:6443/prefix");
        pinned.tls_server_name = Some("api.internal".into());
        let (_, base) = http(&pinned, None, std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(base, "https://api.internal:6443/prefix");
        // A stored name that is not a clean DNS name (a cluster an older version kept) is
        // refused, never sent past the pin.
        for bad in [
            "10.0.0.5",
            "169.254.169.254",
            "evil.example/",
            "evil.example?x",
            "evil.example#x",
            "x@10.0.0.5",
        ] {
            pinned.tls_server_name = Some(bad.into());
            let refused = http(&pinned, None, std::time::Duration::from_secs(5))
                .map(|(_, base)| base)
                .unwrap_err()
                .to_string();
            assert!(refused.contains("refused-kubeconfig"), "{bad}: {refused}");
        }
    }

    #[test]
    fn the_stored_credential_names_its_kind() {
        let (kind, doc) = stored_credential(&Credential::Token("s3cret".into()));
        assert_eq!(kind, "token");
        assert!(
            doc.contains("s3cret"),
            "the sealed document holds the value"
        );
        let (kind, _) = stored_credential(&Credential::ClientCertificate {
            certificate_pem: "c".into(),
            key_pem: "k".into(),
        });
        assert_eq!(kind, "client-certificate");
    }
}
