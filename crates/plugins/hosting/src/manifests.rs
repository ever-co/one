//! The Kubernetes objects of one hosted site (pure functions, so they can be tested).

use std::collections::BTreeMap;

use ever_one_deploy_api::is_zone_host;
use serde_json::{Value, json};

/// What a site's objects are built from.
pub(crate) struct Site<'a> {
    /// `site-<hash>`: the name of every object.
    pub(crate) name: &'a str,
    pub(crate) namespace: &'a str,
    pub(crate) image: &'a str,
    pub(crate) project_id: &'a str,
    pub(crate) env: &'a str,
    /// The preview ref's key (`branch:feature/x`), empty for the environment itself.
    pub(crate) ref_key: &'a str,
    pub(crate) render_id: &'a str,
    /// Hosts the Ingress answers on (the platform host first, then attached domains).
    pub(crate) hosts: &'a [String],
    pub(crate) ingress_class: Option<&'a str>,
    /// The wildcard certificate secret for the platform zone.
    pub(crate) tls_secret: Option<&'a str>,
    /// cert-manager issuer for attached (custom) domains.
    pub(crate) cluster_issuer: Option<&'a str>,
    pub(crate) zone: &'a str,
    pub(crate) cpu: Option<&'a str>,
    pub(crate) memory: Option<&'a str>,
}

/// The container port every site listens on.
pub(crate) const PORT: u16 = 3000;

fn labels(s: &Site<'_>) -> Value {
    let mut labels = json!({
        "app.kubernetes.io/managed-by": "ever-one",
        "app.kubernetes.io/name": s.name,
        "ever-one/project": s.project_id,
        "ever-one/env": s.env,
    });
    // A ref name is not a valid label value (63 of `[A-Za-z0-9-_.]`): its hash is.
    if !s.ref_key.is_empty() {
        labels["ever-one/ref"] = json!(ref8(s.ref_key));
    }
    labels
}

/// 8 hex of a preview ref key: what labels and meter ids name a ref by.
pub(crate) fn ref8(ref_key: &str) -> String {
    ever_one_deploy_api::ref_tag(ref_key)
}

/// `site-<16 hex>` from the project, environment and preview ref: a stable, DNS-safe name. An
/// environment's name (empty ref) is what it always was, so running sites keep their objects.
pub(crate) fn site_name(project_id: &str, env: &str, ref_key: &str) -> String {
    let seed = if ref_key.is_empty() {
        format!("{project_id}/{env}")
    } else {
        format!("{project_id}/{env}/{ref_key}")
    };
    let digest = ring::digest::digest(&ring::digest::SHA256, seed.as_bytes());
    format!("site-{}", hex::encode(&digest.as_ref()[..8]))
}

/// The site's environment, as a Secret (values never sit in the Deployment).
pub(crate) fn secret(s: &Site<'_>, env: &BTreeMap<String, String>) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": { "name": s.name, "namespace": s.namespace, "labels": labels(s) },
        "type": "Opaque",
        "stringData": env,
    })
}

pub(crate) fn deployment(s: &Site<'_>) -> Value {
    let mut limits = serde_json::Map::new();
    if let Some(c) = s.cpu {
        limits.insert("cpu".into(), json!(c));
    }
    if let Some(m) = s.memory {
        limits.insert("memory".into(), json!(m));
    }
    let resources = if limits.is_empty() {
        json!({})
    } else {
        json!({ "limits": limits, "requests": limits })
    };
    json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": { "name": s.name, "namespace": s.namespace, "labels": labels(s) },
        "spec": {
            "replicas": 1,
            "selector": { "matchLabels": { "app.kubernetes.io/name": s.name } },
            "strategy": { "type": "RollingUpdate", "rollingUpdate": { "maxUnavailable": 0, "maxSurge": 1 } },
            "template": {
                "metadata": {
                    "labels": labels(s),
                    // A new render is a new pod template: re-pointing rolls the site over.
                    "annotations": { "ever-one/render": s.render_id },
                },
                "spec": {
                    "automountServiceAccountToken": false,
                    "enableServiceLinks": false,
                    "securityContext": { "runAsNonRoot": true, "runAsUser": 10001, "runAsGroup": 10001,
                        "fsGroup": 10001, "seccompProfile": { "type": "RuntimeDefault" } },
                    "containers": [{
                        "name": "site",
                        "image": s.image,
                        "args": ["site"],
                        "env": [
                            { "name": "PORT", "value": PORT.to_string() },
                            { "name": "EVER_SITE_DIR", "value": "/site" },
                        ],
                        "envFrom": [{ "secretRef": { "name": s.name } }],
                        "ports": [{ "name": "http", "containerPort": PORT }],
                        "readinessProbe": { "tcpSocket": { "port": PORT }, "periodSeconds": 5 },
                        "resources": resources,
                        "volumeMounts": [{ "name": "site", "mountPath": "/site" }],
                        "securityContext": { "allowPrivilegeEscalation": false,
                            "readOnlyRootFilesystem": true, "capabilities": { "drop": ["ALL"] } },
                    }],
                    "volumes": [{ "name": "site", "emptyDir": {} }],
                },
            },
        },
    })
}

pub(crate) fn service(s: &Site<'_>) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": { "name": s.name, "namespace": s.namespace, "labels": labels(s) },
        "spec": {
            "selector": { "app.kubernetes.io/name": s.name },
            "ports": [{ "name": "http", "port": 80, "targetPort": PORT }],
        },
    })
}

/// Tenant isolation: traffic in only from the ingress controller's namespace; traffic out only to
/// DNS and the public internet (never cluster, node or metadata addresses), plus the CIDRs the
/// operator allows (e.g. where the platform serves render bundles inside the cluster).
pub(crate) fn network_policy(
    s: &Site<'_>,
    ingress_namespace: &str,
    egress_allow: &[String],
) -> Value {
    let mut egress = vec![
        json!({ "to": [{ "namespaceSelector": {}, "podSelector": { "matchLabels": { "k8s-app": "kube-dns" } } }],
                "ports": [{ "protocol": "UDP", "port": 53 }, { "protocol": "TCP", "port": 53 }] }),
        json!({ "to": [{ "ipBlock": { "cidr": "0.0.0.0/0", "except": [
            "10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "169.254.0.0/16", "100.64.0.0/10",
            "127.0.0.0/8" ] } }] }),
    ];
    for cidr in egress_allow {
        egress.push(json!({ "to": [{ "ipBlock": { "cidr": cidr } }] }));
    }
    json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "NetworkPolicy",
        "metadata": { "name": s.name, "namespace": s.namespace, "labels": labels(s) },
        "spec": {
            "podSelector": { "matchLabels": { "app.kubernetes.io/name": s.name } },
            "policyTypes": ["Ingress", "Egress"],
            "ingress": [{
                "from": [{ "namespaceSelector": { "matchLabels": {
                    "kubernetes.io/metadata.name": ingress_namespace } } }],
                "ports": [{ "protocol": "TCP", "port": PORT }],
            }],
            "egress": egress,
        },
    })
}

pub(crate) fn ingress(s: &Site<'_>) -> Value {
    let rules: Vec<Value> = s
        .hosts
        .iter()
        .map(|h| {
            json!({ "host": h, "http": { "paths": [{ "path": "/", "pathType": "Prefix",
                "backend": { "service": { "name": s.name, "port": { "number": 80 } } } }] } })
        })
        .collect();
    let (platform, custom): (Vec<&String>, Vec<&String>) =
        s.hosts.iter().partition(|h| is_zone_host(h, s.zone));
    let mut tls = Vec::new();
    if let (Some(secret), false) = (s.tls_secret, platform.is_empty()) {
        tls.push(json!({ "hosts": platform, "secretName": secret }));
    }
    let mut annotations = serde_json::Map::new();
    if let (Some(issuer), false) = (s.cluster_issuer, custom.is_empty()) {
        annotations.insert("cert-manager.io/cluster-issuer".into(), json!(issuer));
        tls.push(json!({ "hosts": custom, "secretName": format!("{}-custom-tls", s.name) }));
    }
    let mut spec = json!({ "rules": rules, "tls": tls });
    if let Some(class) = s.ingress_class {
        spec["ingressClassName"] = json!(class);
    }
    json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "Ingress",
        "metadata": { "name": s.name, "namespace": s.namespace, "labels": labels(s),
            "annotations": annotations },
        "spec": spec,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{Site, deployment, ingress, secret, service, site_name};

    fn site(hosts: &[String]) -> Site<'_> {
        Site {
            name: "site-abc",
            namespace: "ever-one-sites",
            image: "ghcr.io/ever-co/ever-one-runner:1",
            project_id: "p1",
            env: "production",
            ref_key: "",
            render_id: "rnd_1",
            hosts,
            ingress_class: Some("traefik"),
            tls_secret: Some("ever-live-wildcard"),
            cluster_issuer: Some("letsencrypt"),
            zone: "ever.app",
            cpu: Some("500m"),
            memory: Some("512Mi"),
        }
    }

    #[test]
    fn sites_are_locked_down_and_roll_on_a_new_render() {
        let hosts = vec!["one-acme.ever.app".to_owned()];
        let d = deployment(&site(&hosts));
        let pod = &d["spec"]["template"]["spec"];
        assert_eq!(pod["automountServiceAccountToken"], false);
        assert_eq!(
            pod["containers"][0]["securityContext"]["readOnlyRootFilesystem"],
            true
        );
        assert_eq!(pod["containers"][0]["args"][0], "site");
        assert_eq!(
            d["spec"]["template"]["metadata"]["annotations"]["ever-one/render"],
            "rnd_1"
        );
        assert_eq!(
            service(&site(&hosts))["spec"]["ports"][0]["targetPort"],
            3000
        );
        let env = BTreeMap::from([("A".to_owned(), "1".to_owned())]);
        assert_eq!(secret(&site(&hosts), &env)["stringData"]["A"], "1");
        assert!(site_name("p1", "production", "").starts_with("site-"));
        assert_eq!(site_name("p1", "production", "").len(), 21);
    }

    #[test]
    fn custom_domains_get_their_own_certificate() {
        let hosts = vec![
            "one-acme.ever.app".to_owned(),
            "careers.acme.com".to_owned(),
        ];
        let i = ingress(&site(&hosts));
        assert_eq!(i["spec"]["rules"].as_array().unwrap().len(), 2);
        assert_eq!(i["spec"]["tls"][0]["secretName"], "ever-live-wildcard");
        assert_eq!(i["spec"]["tls"][0]["hosts"][0], "one-acme.ever.app");
        assert_eq!(i["spec"]["tls"][1]["hosts"][0], "careers.acme.com");
        assert_eq!(
            i["metadata"]["annotations"]["cert-manager.io/cluster-issuer"],
            "letsencrypt"
        );
        assert_eq!(i["spec"]["ingressClassName"], "traefik");
    }

    #[test]
    fn only_one_label_zone_hosts_use_the_wildcard_certificate() {
        // `*.ever.app` covers one label (RFC 6125 §6.4.3): a deeper name under the zone is a
        // custom domain as far as certificates go.
        let hosts = vec![
            "one-acme.ever.app".to_owned(),
            "pr-1.one-acme.ever.app".to_owned(),
            "evilever.app".to_owned(),
        ];
        let i = ingress(&site(&hosts));
        assert_eq!(i["spec"]["tls"][0]["secretName"], "ever-live-wildcard");
        assert_eq!(
            i["spec"]["tls"][0]["hosts"],
            serde_json::json!(["one-acme.ever.app"])
        );
        assert_eq!(
            i["spec"]["tls"][1]["hosts"],
            serde_json::json!(["pr-1.one-acme.ever.app", "evilever.app"])
        );
    }

    #[test]
    fn site_names_of_environments_do_not_change() {
        // Kubernetes objects are named from these; a change would orphan every running site.
        assert_eq!(site_name("p1", "production", ""), "site-5baf31eb33610400");
        assert_eq!(site_name("prj_1", "preview", ""), "site-71f2a4a513396fdb");
        // Each preview ref has its own objects, labelled by the ref's hash.
        let a = site_name("prj_1", "preview", "branch:feature/a");
        assert_ne!(a, site_name("prj_1", "preview", ""));
        assert_ne!(a, site_name("prj_1", "preview", "branch:feature/b"));
        let hosts = vec!["one-acme-feature-a.ever.app".to_owned()];
        let mut s = site(&hosts);
        s.ref_key = "branch:feature/a";
        let d = deployment(&s);
        assert_eq!(
            d["metadata"]["labels"]["ever-one/ref"],
            super::ref8("branch:feature/a")
        );
        assert_eq!(super::ref8("branch:feature/a").len(), 8);
        assert!(
            deployment(&site(&hosts))["metadata"]["labels"]
                .get("ever-one/ref")
                .is_none()
        );
    }

    #[test]
    fn sites_are_fenced_in() {
        let hosts = vec!["one-acme.ever.app".to_owned()];
        let np = super::network_policy(&site(&hosts), "traefik", &["10.43.0.0/16".to_owned()]);
        assert_eq!(np["spec"]["policyTypes"][1], "Egress");
        let except = np["spec"]["egress"][1]["to"][0]["ipBlock"]["except"]
            .as_array()
            .unwrap();
        assert!(except.iter().any(|c| c == "169.254.0.0/16"));
        assert_eq!(
            np["spec"]["egress"][2]["to"][0]["ipBlock"]["cidr"],
            "10.43.0.0/16"
        );
        assert_eq!(
            np["spec"]["ingress"][0]["from"][0]["namespaceSelector"]["matchLabels"]["kubernetes.io/metadata.name"],
            "traefik"
        );
    }
}
