//! Trusted cluster settings, with references to pre-provisioned gateway material.

use super::{
    FRONT, FRONT_PORT, ImageRef, NETWORK, NS, Object, PEER, PROBE, Refusals, SERVICES,
    SERVICES_PORT, Value, exact_host, json, object, pinned, refuse, suffix, valid_name,
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use std::collections::BTreeMap;

/// Inputs from the attached cluster and the approved gateway installation, never an app.
#[derive(Debug, Clone)]
pub struct Gateway {
    /// Logical gateway id, workspace and target.
    pub id: String,
    /// Owning workspace.
    pub workspace: String,
    /// Attached cluster.
    pub target: String,
    /// The home host at this gateway.
    pub home: String,
    /// Expected owner of the pinned policy key.
    pub owner: String,
    /// Public P-256 JWK.
    pub policy_key: Value,
    /// Server image with ever-app-gateway as its entry point.
    pub image: ImageRef,
    /// Caddy v2 image for the loopback-to-HTTPS control link.
    pub bridge: ImageRef,
    /// DNS name of One. It is also the signed HTTPS audience.
    pub control_host: String,
    /// Name of the gateway's pre-provisioned Secret. Contains only store and keys.
    pub secret: String,
    /// Namespace that runs the trusted edge controller.
    pub controller: String,
    /// Labels of that controller's pods, in the same selector as its namespace.
    pub controller_labels: BTreeMap<String, String>,
    /// Trusted proxy networks. The gateway checks forwarded headers against these.
    pub entry_ranges: Vec<String>,
    /// The HTTPS section on a Gateway API listener.
    pub listener: String,
}

/// Ordered prerequisite manifests. The gateway namespace and Secret precede the server.
#[derive(Debug, Clone)]
pub struct Installation {
    /// Restricted namespace for this gateway only.
    pub namespace: Object,
    /// The only policy in that namespace.
    pub isolation: Object,
    /// Configuration, disruption budget, gateway and Services.
    pub resources: Vec<Object>,
    pub(super) workspace: String,
    pub(super) home: String,
    pub(super) listener: String,
    pub(super) image: String,
}

fn identifier(text: &str, prefix: &str) -> bool {
    text.strip_prefix(prefix).is_some_and(|id| {
        !id.is_empty()
            && id.len() <= 56
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    })
}

fn valid_key(key: &Value) -> bool {
    key.as_object().is_some_and(|map| map.len() == 4)
        && key["kty"] == "EC"
        && key["crv"] == "P-256"
        && ["x", "y"].iter().all(|coordinate| {
            key[coordinate].as_str().is_some_and(|text| {
                URL_SAFE_NO_PAD
                    .decode(text)
                    .is_ok_and(|bytes| bytes.len() == 32)
            })
        })
}

fn proxy_network(text: &str) -> bool {
    let Some((addr, bits)) = text.split_once('/') else {
        return false;
    };
    match (addr.parse::<std::net::IpAddr>(), bits.parse::<u8>()) {
        (Ok(ip), Ok(bits)) => bits > 0 && bits <= if ip.is_ipv4() { 32 } else { 128 },
        _ => false,
    }
}

fn context() -> Value {
    json!({"runAsNonRoot":true,"readOnlyRootFilesystem":true,
        "allowPrivilegeEscalation":false,"capabilities":{"drop":["ALL"]}})
}

fn restricted() -> Value {
    json!({"automountServiceAccountToken":false,"enableServiceLinks":false,
       "securityContext":{"runAsNonRoot":true,"runAsUser":10001,"runAsGroup":10001,"fsGroup":10001,
         "seccompProfile":{"type":"RuntimeDefault"}}})
}

fn resources() -> Value {
    json!({"requests":{"cpu":"50m","memory":"64Mi"},"limits":{"cpu":"1","memory":"512Mi"}})
}

impl Gateway {
    /// Build the restricted installation, without credentials or a control-plane request.
    ///
    /// # Errors
    /// An unpinned image, secret value, invalid identity or missing trust boundary.
    pub fn render(&self) -> Result<Installation, Refusals> {
        if !identifier(&self.id, "gtw_")
            || !identifier(&self.workspace, "wks_")
            || !identifier(&self.target, "tgt_")
            || !identifier(&self.owner, "cp_")
            || !exact_host(&self.home)
            || !exact_host(&self.control_host)
            || !valid_key(&self.policy_key)
            || !pinned(&self.image)
            || !pinned(&self.bridge)
            || !valid_name(&self.secret)
            || !valid_name(&self.controller)
            || self.controller_labels.is_empty()
            || self.controller_labels.values().any(String::is_empty)
            || self.entry_ranges.is_empty()
            || !self.entry_ranges.iter().all(|n| proxy_network(n))
        {
            return Err(refuse(
                "invalid gateway identity, pin, image, Secret or controller boundary",
            ));
        }
        let ns = format!(
            "eo-gateway-{}",
            suffix(&json!([self.id, self.workspace, self.target]))
        );
        if ns == self.controller {
            return Err(refuse(
                "gateway and ingress controller must occupy different namespaces",
            ));
        }
        let namespace = object(json!({
            "apiVersion":"v1","kind":"Namespace","metadata":{"name":ns,"labels":{
                PEER:ns,"pod-security.kubernetes.io/enforce":"restricted",
                "pod-security.kubernetes.io/warn":"restricted","pod-security.kubernetes.io/audit":"restricted"
            }}
        }))?;
        let isolation = object(json!({
            "apiVersion":"networking.k8s.io/v1","kind":"NetworkPolicy",
            "metadata":{"name":NETWORK,"namespace":ns},
            "spec":{"podSelector":{},"policyTypes":["Ingress"],"ingress":[
                {"from":[{"namespaceSelector":{"matchLabels":{NS:self.controller}},
                          "podSelector":{"matchLabels":self.controller_labels}}],
                 "ports":[{"protocol":"TCP","port":FRONT_PORT}]},
                {"from":[{"namespaceSelector":{"matchLabels":{PEER:ns}}},
                         {"podSelector":{"matchLabels":{PROBE:"true"}}}],
                 "ports":[{"protocol":"TCP","port":SERVICES_PORT}]}
            ]}
        }))?;
        let selector = json!({PEER:"server"});
        let service = |name: &str, port: u16| {
            object(json!({
                "apiVersion":"v1","kind":"Service","metadata":{"name":name,"namespace":ns},
                "spec":{"selector":selector,"type":"ClusterIP","ports":[{"protocol":"TCP","port":port,"targetPort":port}]}
            }))
        };
        let budget = object(json!({
            "apiVersion":"policy/v1","kind":"PodDisruptionBudget","metadata":{"name":FRONT,"namespace":ns},
            "spec":{"minAvailable":1,"selector":{"matchLabels":selector}}
        }))?;
        Ok(Installation {
            namespace,
            isolation,
            resources: vec![
                self.config(&ns)?,
                budget,
                self.server(&ns, &selector)?,
                service(FRONT, FRONT_PORT)?,
                service(SERVICES, SERVICES_PORT)?,
            ],
            workspace: self.workspace.clone(),
            home: self.home.clone(),
            listener: self.listener.clone(),
            image: self.image.reference(),
        })
    }

    fn config(&self, ns: &str) -> Result<Object, Refusals> {
        let pin = json!({"owner":self.owner,"key":self.policy_key});
        // The gateway's signed control link deliberately refuses cleartext off-loopback.
        // Never allow an app to supply proxy configuration or change the HTTPS authority.
        let bridge = format!(
            "{{\n\tadmin off\n\tauto_https off\n\tpersist_config off\n}}\nhttp://:9080 {{\n\tbind 127.0.0.1\n\treverse_proxy https://{} {{\n\t\theader_up Host {}\n\t}}\n}}\n",
            self.control_host, self.control_host
        );
        object(
            json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":FRONT,"namespace":ns},
            "immutable":true,"data":{"pin.json":pin.to_string(),"Caddyfile":bridge}}),
        )
    }

    fn server(&self, ns: &str, selector: &Value) -> Result<Object, Refusals> {
        let mut pod = restricted();
        pod["affinity"] = json!({"podAntiAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":[{
            "topologyKey":"kubernetes.io/hostname","labelSelector":{"matchLabels":selector}
        }]}});
        pod["volumes"] = json!([
            {"name":"config","configMap":{"name":FRONT}},
            {"name":"vault","secret":{"secretName":self.secret,"defaultMode":288,"items":[{"key":"keys","path":"keys"}]}}
        ]);
        pod["containers"] = json!([
            {
                "name":"gateway","image":self.image.reference(),"securityContext":context(),"resources":resources(),
                "args":["serve","--reach","cluster","--gateway",self.id,"--workspace",self.workspace,"--home",self.home,
                    "--pin","/etc/gateway/pin.json","--keys","/run/vault/keys","--schema","app_gateway",
                    "--front",format!("port:0.0.0.0:{FRONT_PORT}"),"--services",format!("0.0.0.0:{SERVICES_PORT}"),
                    "--entry-range",self.entry_ranges.join(","),"--link","port:127.0.0.1:9080",
                    "--link-audience",format!("https://{}",self.control_host),"--digest",self.image.digest],
                "env":[{"name":"EVER_APP_GATEWAY_STORE","valueFrom":{"secretKeyRef":{"name":self.secret,"key":"store"}}}],
                "volumeMounts":[{"name":"config","mountPath":"/etc/gateway","readOnly":true},
                                {"name":"vault","mountPath":"/run/vault","readOnly":true}],
                "readinessProbe":{"tcpSocket":{"port":FRONT_PORT}},
                "livenessProbe":{"tcpSocket":{"port":SERVICES_PORT},"initialDelaySeconds":30}
            },
            {
                "name":"control-link","image":self.bridge.reference(),"securityContext":context(),"resources":resources(),
                "command":["caddy"],"args":["run","--config","/etc/gateway/Caddyfile","--adapter","caddyfile"],
                "volumeMounts":[{"name":"config","mountPath":"/etc/gateway","readOnly":true}]
            }
        ]);
        object(json!({
            "apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":FRONT,"namespace":ns},
            "spec":{"replicas":2,"selector":{"matchLabels":selector},
                "template":{"metadata":{"labels":selector},"spec":pod}}
        }))
    }
}

impl Installation {
    /// A fresh, short-lived Job with no gateway identity or store. The process first
    /// reaches the key service, then requires repeated TCP isolation from the app.
    /// Before starting any app, pass None to check the restricted gateway front.
    ///
    /// # Errors
    /// An invalid attempt id.
    pub fn probe(
        &self,
        candidate: Option<&super::Candidate>,
        attempt: &str,
        pods: &[std::net::Ipv4Addr],
    ) -> Result<Object, Refusals> {
        if !valid_name(attempt)
            || pods.is_empty()
            || pods.len() > 32
            || pods.iter().any(|ip| !ip.is_private())
        {
            return Err(refuse("invalid private network probe id or pod addresses"));
        }
        let mut pod = restricted();
        pod["restartPolicy"] = json!("Never");
        let (service, port) = candidate.map_or_else(
            || (FRONT.to_owned(), FRONT_PORT),
            |candidate| {
                (
                    format!("{}.{}", candidate.service, candidate.namespace.name),
                    candidate.port,
                )
            },
        );
        pod["containers"] = json!([{
            "name":"isolation","image":self.image,"securityContext":context(),"resources":resources(),
            "args":["check-isolation","--service",service,
                    "--port",port.to_string(),"--pods",pods.iter().map(ToString::to_string).collect::<Vec<_>>().join(",")]
        }]);
        object(json!({
            "apiVersion":"batch/v1","kind":"Job","metadata":{"name":attempt,"namespace":self.namespace.name},
            "spec":{"backoffLimit":0,"activeDeadlineSeconds":45,"ttlSecondsAfterFinished":120,
                "template":{"metadata":{"labels":{PROBE:"true"}},"spec":pod}}
        }))
    }
}
