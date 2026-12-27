//! TLS for routes on a cluster (spec 028 / H07 decision 16).
//!
//! - `upstream-terminated`: something in front of the cluster terminates TLS; routes are plain
//!   HTTP and nothing is issued.
//! - `cert-manager` (the default): every host of an Ingress route gets a certificate through
//!   cert-manager's issuer annotation, from the cluster's named `ClusterIssuer`, or from a
//!   namespaced ACME `Issuer ever-one-acme` (HTTP-01 through the route's own ingress class) that
//!   Ever One writes into the namespace when the installation names an ACME directory. Ever One
//!   writes nothing cluster-scoped and never copies a DNS token into a cluster: a wildcard host
//!   needs the cluster owner's DNS-01 `ClusterIssuer`.
//! - `custom-only`: only uploaded certificates (none can be uploaded in this build).
//!
//! A host that would get no certificate is **refused at plan**, with the fix in the message.
//! A route without a host is served on every host the controller serves, as plain HTTP.
//! Routes on a Gateway get their certificates from the named Gateway's own listeners.

use base64::Engine as _;
use serde_json::{Value, json};

use crate::names::{self, label};

/// The namespaced ACME issuer's name.
pub const ACME_ISSUER: &str = "ever-one-acme";

/// The annotation cert-manager reads on an Ingress to issue from a namespaced issuer.
pub const ISSUER_ANNOTATION: &str = "cert-manager.io/issuer";

/// The annotation cert-manager reads on an Ingress to issue from a cluster issuer.
pub const CLUSTER_ISSUER_ANNOTATION: &str = "cert-manager.io/cluster-issuer";

/// The annotation cert-manager writes on a certificate's Secret (how a Secret it issued is told
/// apart from an uploaded one).
pub const CERTIFICATE_NAME_ANNOTATION: &str = "cert-manager.io/certificate-name";

/// Where a namespaced ACME issuer gets certificates from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Acme {
    /// The ACME directory URL.
    pub server: String,
    /// The account's contact address.
    pub email: String,
    /// The directory's CA (PEM), for a private ACME server; `None` for a public one.
    pub ca_pem: Option<String>,
}

/// How a cluster's routes get TLS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tls {
    /// Terminated in front of the cluster: plain HTTP routes.
    UpstreamTerminated,
    /// cert-manager with the cluster's `ClusterIssuer`.
    ClusterIssuer(String),
    /// cert-manager with the namespaced ACME issuer Ever One writes.
    NamespaceAcme(Acme),
    /// No certificate can be had; the text says why and how to fix it.
    Refused(String),
}

impl Default for Tls {
    fn default() -> Self {
        Self::Refused(
            "name the cluster's ClusterIssuer (`kubernetes.update --cluster-issuer`), name an ACME directory in the plugin's settings (`acme`), or set the cluster's `tls_mode` to `upstream-terminated`".to_owned(),
        )
    }
}

/// The name of the Secret an Ingress route's certificate is kept in.
#[must_use]
pub fn secret_name(route_object: &str) -> String {
    names::child_name(route_object, "tls")
}

/// What an Ingress route carries for its certificate.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IngressTls {
    /// cert-manager's issuer annotation (key, value).
    pub annotation: Option<(&'static str, String)>,
    /// The Ingress's `spec.tls`.
    pub spec: Option<Value>,
}

/// What an Ingress route gets for its hosts: cert-manager's issuer annotation and `spec.tls`.
///
/// # Errors
/// The refusal, naming the route, its hosts and the fix, when a host would get no certificate.
pub fn ingress_tls(
    route_name: &str,
    route_object: &str,
    hosts: &[String],
    tls: &Tls,
) -> Result<IngressTls, String> {
    if hosts.is_empty() {
        return Ok(IngressTls::default());
    }
    let certified = |key: &'static str, issuer: String| IngressTls {
        annotation: Some((key, issuer)),
        spec: Some(json!([{ "hosts": hosts, "secretName": secret_name(route_object) }])),
    };
    match tls {
        Tls::UpstreamTerminated => Ok(IngressTls::default()),
        Tls::ClusterIssuer(issuer) => Ok(certified(CLUSTER_ISSUER_ANNOTATION, issuer.clone())),
        Tls::NamespaceAcme(_) if hosts.iter().any(|h| h.starts_with("*.")) => Err(format!(
            "routes/{route_name}: a wildcard host needs a DNS-01 ClusterIssuer on the cluster (`kubernetes.update --cluster-issuer`); HTTP-01 cannot prove it"
        )),
        Tls::NamespaceAcme(_) => Ok(certified(ISSUER_ANNOTATION, ACME_ISSUER.to_owned())),
        Tls::Refused(fix) => Err(format!(
            "routes/{route_name}: no certificate can be had for {}: {fix}",
            hosts.join(", ")
        )),
    }
}

/// The namespaced ACME issuer of `namespace`. `ingress_class` is the class HTTP-01 challenges
/// are answered through (the cluster's default class when `None`).
#[must_use]
pub fn acme_issuer(namespace: &str, acme: &Acme, ingress_class: Option<&str>) -> Value {
    let mut solver = json!({ "http01": { "ingress": {} } });
    if let Some(class) = ingress_class {
        solver["http01"]["ingress"]["ingressClassName"] = json!(class);
    }
    let mut spec = json!({
        "server": acme.server,
        "email": acme.email,
        "privateKeySecretRef": { "name": format!("{ACME_ISSUER}-account") },
        "solvers": [solver],
    });
    if let Some(pem) = &acme.ca_pem {
        spec["caBundle"] = json!(base64::engine::general_purpose::STANDARD.encode(pem));
    }
    json!({
        "apiVersion": "cert-manager.io/v1",
        "kind": "Issuer",
        "metadata": {
            "name": ACME_ISSUER,
            "namespace": namespace,
            "labels": { label::MANAGED_BY: names::MANAGED_BY, crate::policy::SCOPE: "namespace" },
        },
        "spec": { "acme": spec },
    })
}

#[cfg(test)]
mod tests {
    use super::{
        ACME_ISSUER, Acme, CLUSTER_ISSUER_ANNOTATION, ISSUER_ANNOTATION, IngressTls, Tls,
        acme_issuer, ingress_tls,
    };

    fn hosts(h: &str) -> Vec<String> {
        vec![h.to_owned()]
    }

    fn acme() -> Tls {
        Tls::NamespaceAcme(Acme {
            server: "https://acme.test/dir".into(),
            email: "ops@acme.test".into(),
            ca_pem: None,
        })
    }

    /// A-H07-11, the plan half: each mode gives its certificate or refuses with the fix.
    #[test]
    fn each_mode_gives_its_certificate_or_refuses_with_the_fix() {
        let shop = hosts("shop.acme.test");
        let by_cluster = ingress_tls(
            "web",
            "res-web",
            &shop,
            &Tls::ClusterIssuer("letsencrypt".into()),
        )
        .unwrap();
        assert_eq!(
            by_cluster.annotation,
            Some((CLUSTER_ISSUER_ANNOTATION, "letsencrypt".to_owned()))
        );
        assert_eq!(by_cluster.spec.unwrap()[0]["secretName"], "res-web-tls");
        let by_acme = ingress_tls("web", "res-web", &shop, &acme()).unwrap();
        assert_eq!(
            by_acme.annotation,
            Some((ISSUER_ANNOTATION, ACME_ISSUER.to_owned()))
        );
        let plain = ingress_tls("web", "res-web", &shop, &Tls::UpstreamTerminated).unwrap();
        assert_eq!(
            plain,
            IngressTls::default(),
            "terminated in front: plain HTTP"
        );
        let refused = ingress_tls("web", "res-web", &shop, &Tls::default()).unwrap_err();
        assert!(
            refused.starts_with("routes/web: no certificate can be had for shop.acme.test")
                && refused.contains("upstream-terminated"),
            "{refused}"
        );
        let wildcard = ingress_tls("web", "res-web", &hosts("*.acme.test"), &acme()).unwrap_err();
        assert!(wildcard.contains("DNS-01"), "{wildcard}");
        // A route with no host needs no certificate (the control of the refusal).
        assert!(ingress_tls("web", "res-web", &[], &Tls::default()).is_ok());
    }

    #[test]
    fn the_acme_issuer_is_namespaced_and_answers_through_the_route_class() {
        let issuer = acme_issuer(
            "shop-prod",
            &Acme {
                server: "https://pebble:14000/dir".into(),
                email: "t@t.test".into(),
                ca_pem: Some("PEM".into()),
            },
            Some("traefik"),
        );
        assert_eq!(issuer["kind"], "Issuer", "never a ClusterIssuer");
        assert_eq!(issuer["metadata"]["namespace"], "shop-prod");
        assert_eq!(
            issuer["spec"]["acme"]["solvers"][0]["http01"]["ingress"]["ingressClassName"],
            "traefik"
        );
        assert_eq!(issuer["spec"]["acme"]["caBundle"], "UEVN");
        let public = acme_issuer(
            "shop-prod",
            &Acme {
                server: "https://acme.test/dir".into(),
                email: "t@t.test".into(),
                ca_pem: None,
            },
            None,
        );
        assert!(public["spec"]["acme"].get("caBundle").is_none());
        assert!(
            public["spec"]["acme"]["solvers"][0]["http01"]["ingress"]
                .get("ingressClassName")
                .is_none()
        );
    }
}
