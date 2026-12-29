//! Promotion evidence is local to one invocation. No caller-supplied "ready" bit.
//! Recheck fresh positive and negative probes against the same ready pods and objects.

use ever_one_k8s_apply::{Client, encode_query};
use ever_one_k8s_render::objects::Object;
use serde_json::Value;
use std::{collections::BTreeSet, net::Ipv4Addr, time::Duration};

use super::{PrivatePlan, TargetError, admission, invalid, refused, waiting};

#[derive(Default, PartialEq, Eq)]
pub(super) struct Snapshot {
    identities: BTreeSet<(String, u64)>,
    addresses: BTreeSet<Ipv4Addr>,
    gateway_addresses: BTreeSet<Ipv4Addr>,
}

fn uid(object: &Value) -> Result<&str, TargetError> {
    object["metadata"]["uid"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("missing Kubernetes object identity"))
}

impl Snapshot {
    fn remember(&mut self, object: &Value) -> Result<(), TargetError> {
        let id = uid(object)?.to_owned();
        let generation = object["metadata"]["generation"]
            .as_u64()
            .unwrap_or_default();
        // Both HTTPRoutes refer to the same TLS Gateway.
        if self
            .identities
            .iter()
            .any(|(seen, rev)| seen == &id && *rev != generation)
        {
            return Err(waiting("object generation changed during admission"));
        }
        self.identities.insert((id, generation));
        Ok(())
    }
}

fn current(conditions: &Value, generation: &Value, required: &[&str]) -> bool {
    generation.as_u64().is_some_and(|generation| generation > 0)
        && conditions.as_array().is_some_and(|items| {
            required.iter().all(|kind| {
                items.iter().any(|c| {
                    c["type"] == *kind
                        && c["status"] == "True"
                        && c["observedGeneration"] == *generation
                })
            })
        })
}

async fn route(
    client: &Client,
    object: &Object,
    live: &Value,
    snapshot: &mut Snapshot,
) -> Result<(), TargetError> {
    let spec = &live["spec"];
    let status = &live["status"];
    if object.info.kind == "HTTPRoute" {
        let parent = &spec["parentRefs"][0];
        let name = parent["name"]
            .as_str()
            .ok_or_else(|| invalid("missing gateway name"))?;
        let ns = parent["namespace"]
            .as_str()
            .ok_or_else(|| invalid("missing gateway namespace"))?;
        let attached = status["parents"].as_array().is_some_and(|parents| {
            parents.iter().any(|p| {
                let actual = &p["parentRef"];
                actual["name"] == name
                    && actual["namespace"] == ns
                    && actual["sectionName"] == parent["sectionName"]
                    && current(
                        &p["conditions"],
                        &live["metadata"]["generation"],
                        &["Accepted", "ResolvedRefs"],
                    )
            })
        });
        let path = format!("/apis/gateway.networking.k8s.io/v1/namespaces/{ns}/gateways/{name}");
        let edge = client
            .get(&path)
            .await
            .map_err(|e| admission::api(&e))?
            .ok_or_else(|| waiting("missing HTTPS gateway"))?;
        let tls = edge["spec"]["listeners"]
            .as_array()
            .is_some_and(|listeners| {
                listeners.iter().any(|l| {
                    l["name"] == parent["sectionName"]
                        && l["protocol"] == "HTTPS"
                        && l["port"] == 443
                        && (l["tls"]["mode"].is_null() || l["tls"]["mode"] == "Terminate")
                        && l["tls"]["certificateRefs"]
                            .as_array()
                            .is_some_and(|certs| !certs.is_empty())
                })
            });
        let programmed = edge["status"]["listeners"]
            .as_array()
            .is_some_and(|listeners| {
                listeners.iter().any(|l| {
                    l["name"] == parent["sectionName"]
                        && current(
                            &l["conditions"],
                            &edge["metadata"]["generation"],
                            &["Programmed", "ResolvedRefs"],
                        )
                })
            });
        if !attached || !tls || !programmed || !edge["metadata"]["deletionTimestamp"].is_null() {
            return Err(waiting(
                "HTTPS listener, route or gateway reference not accepted",
            ));
        }
        snapshot.remember(&edge)?;
    } else {
        let cert = spec["tls"][0]["secretName"]
            .as_str()
            .ok_or_else(|| invalid("missing Ingress TLS"))?;
        let ns = object
            .namespace
            .as_deref()
            .ok_or_else(|| invalid("missing Ingress namespace"))?;
        let path = format!("/apis/cert-manager.io/v1/namespaces/{ns}/certificates/{cert}");
        let certificate = client
            .get(&path)
            .await
            .map_err(|e| admission::api(&e))?
            .ok_or_else(|| waiting("missing Ingress certificate"))?;
        if !status["loadBalancer"]["ingress"]
            .as_array()
            .is_some_and(|items| {
                items.iter().any(|item| {
                    ["ip", "hostname"]
                        .iter()
                        .any(|k| item[k].as_str().is_some_and(|v| !v.is_empty()))
                })
            })
            || certificate["spec"]["secretName"] != cert
            || certificate["spec"]["dnsNames"] != spec["tls"][0]["hosts"]
            || !certificate["metadata"]["deletionTimestamp"].is_null()
            || !current(
                &certificate["status"]["conditions"],
                &certificate["metadata"]["generation"],
                &["Ready"],
            )
        {
            return Err(waiting("Ingress endpoint or certificate is not ready"));
        }
        snapshot.remember(&certificate)?;
    }
    Ok(())
}

fn ready(deployment: &Value) -> bool {
    let status = &deployment["status"];
    let generation = &deployment["metadata"]["generation"];
    generation.as_u64().is_some_and(|v| v > 0)
        && generation == &status["observedGeneration"]
        && [
            "updatedReplicas",
            "readyReplicas",
            "availableReplicas",
            "replicas",
        ]
        .iter()
        .all(|field| status[field] == deployment["spec"]["replicas"])
}

fn private_ip(pod: &Value) -> Result<Ipv4Addr, TargetError> {
    let ip = pod["status"]["podIP"]
        .as_str()
        .and_then(|s| s.parse::<Ipv4Addr>().ok())
        .filter(Ipv4Addr::is_private)
        .ok_or_else(|| invalid("a private IPv4 pod address is required"))?;
    if let Some(ips) = pod["status"]["podIPs"].as_array()
        && (ips.len() != 1 || ips[0]["ip"] != ip.to_string())
    {
        return Err(invalid("unverified pod address family"));
    }
    Ok(ip)
}

async fn pods(
    client: &Client,
    deployment: &Value,
    app: bool,
    snapshot: &mut Snapshot,
) -> Result<(), TargetError> {
    if !ready(deployment) {
        return Err(waiting("waiting for the exact gateway and app deployments"));
    }
    let ns = deployment["metadata"]["namespace"]
        .as_str()
        .ok_or_else(|| invalid("pod namespace"))?;
    let selector = deployment["spec"]["selector"]["matchLabels"]
        .as_object()
        .ok_or_else(|| invalid("pod selector"))?;
    let labels = selector
        .iter()
        .map(|(key, value)| format!("{key}={}", value.as_str().unwrap_or_default()))
        .collect::<Vec<_>>()
        .join(",");
    let path = format!("/api/v1/namespaces/{ns}/pods");
    let list = client
        .list(
            &path,
            &format!("labelSelector={}", encode_query(&labels)),
            32,
        )
        .await
        .map_err(|e| admission::api(&e))?;
    if list.cut || list.items.len() != deployment["spec"]["replicas"] {
        return Err(waiting("unexpected serving pod count"));
    }
    let template = &deployment["spec"]["template"]["spec"];
    let mut nodes = BTreeSet::new();
    for pod in &list.items {
        let live = &pod["spec"];
        let ready = pod["status"]["conditions"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(|c| c["type"] == "Ready" && c["status"] == "True")
        });
        if !ready
            || pod["status"]["phase"] != "Running"
            || !pod["metadata"]["deletionTimestamp"].is_null()
            || pod["metadata"]["namespace"] != ns
            || !selector
                .iter()
                .all(|(k, v)| pod["metadata"]["labels"][k] == *v)
            || !admission::safe_pod(live, template)
        {
            return Err(waiting("pod differs from the admitted, ready deployment"));
        }
        snapshot.remember(pod)?;
        if app {
            if !snapshot.addresses.insert(private_ip(pod)?) {
                return Err(invalid("duplicate app pod address"));
            }
        } else {
            if !snapshot.gateway_addresses.insert(private_ip(pod)?) {
                return Err(invalid("duplicate gateway pod address"));
            }
            let node = live["nodeName"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| waiting("gateway placement"))?;
            nodes.insert(node);
        }
    }
    if !app && nodes.len() < 2 {
        return Err(waiting("gateway replicas must occupy different nodes"));
    }
    Ok(())
}

/// A completed Job is insufficient if pod admission substituted its image,
/// command or namespace. Check the sole terminated container of this Job UID.
async fn completed_probe(
    client: &Client,
    job: &Object,
    started: &Value,
) -> Result<(), TargetError> {
    let ns = job
        .namespace
        .as_deref()
        .ok_or_else(|| invalid("missing probe namespace"))?;
    let identity = uid(started)?;
    let filter = encode_query(&format!("batch.kubernetes.io/controller-uid={identity}"));
    let list = client
        .list(
            &format!("/api/v1/namespaces/{ns}/pods"),
            &format!("labelSelector={filter}"),
            2,
        )
        .await
        .map_err(|e| admission::api(&e))?;
    let [pod] = list.items.as_slice() else {
        return Err(invalid("expected one isolation probe pod"));
    };
    let owner = pod["metadata"]["ownerReferences"]
        .as_array()
        .is_some_and(|refs| {
            refs.iter().any(|r| {
                r["controller"] == true
                    && r["kind"] == "Job"
                    && r["name"] == job.name
                    && r["uid"] == identity
            })
        });
    let status = &pod["status"]["containerStatuses"][0];
    if list.cut
        || !owner
        || pod["metadata"]["namespace"] != ns
        || !pod["metadata"]["labels"]["one.ever.co/app-gateway"].is_null()
        || pod["status"]["phase"] != "Succeeded"
        || status["name"] != "isolation"
        || status["state"]["terminated"]["exitCode"] != 0
        || !admission::safe_pod(&pod["spec"], &job.body["spec"]["template"]["spec"])
    {
        return Err(invalid("the expected isolation process did not complete"));
    }
    Ok(())
}

impl PrivatePlan {
    pub(super) async fn ready(&self) -> Result<Snapshot, TargetError> {
        let mut snapshot = Snapshot::default();
        self.isolated().await?;
        for object in [
            &self.installation.namespace,
            &self.candidate.namespace,
            &self.installation.isolation,
            &self.candidate.isolation,
        ]
        .into_iter()
        .chain(&self.bindings)
        .chain(&self.installation.resources)
        .chain(&self.candidate.resources)
        .chain(self.candidate.grant.iter())
        .chain([&self.candidate.home_route, &self.candidate.route])
        {
            let live = admission::read(&self.client, object).await?;
            snapshot.remember(&live)?;
            match object.info.kind {
                "Deployment" => {
                    pods(
                        &self.client,
                        &live,
                        object.namespace.as_ref() == Some(&self.candidate.namespace.name),
                        &mut snapshot,
                    )
                    .await?;
                }
                "HTTPRoute" | "Ingress" => {
                    route(&self.client, object, &live, &mut snapshot).await?;
                }
                _ => {}
            }
        }
        Ok(snapshot)
    }

    pub(super) async fn direct_reach(&self, snapshot: &Snapshot) -> Result<(), TargetError> {
        let name = format!("probe-{}", ulid::Ulid::new().to_string().to_lowercase());
        let addresses = snapshot.addresses.iter().copied().collect::<Vec<_>>();
        let job = self
            .installation
            .probe(Some(&self.candidate), &name, &addresses)
            .map_err(refused)?;
        self.run_probe(&job).await
    }

    /// Exercise a real denial on the gateway front and a positive connection on
    /// its key listener before starting the first copy of a new, untrusted app.
    pub(super) async fn gateway_isolated(&self) -> Result<(), TargetError> {
        let gateway = self
            .installation
            .resources
            .iter()
            .find(|r| r.info.kind == "Deployment")
            .ok_or_else(|| invalid("missing gateway deployment"))?;
        let live = admission::read(&self.client, gateway).await?;
        let mut snapshot = Snapshot::default();
        pods(&self.client, &live, false, &mut snapshot).await?;
        let addresses = snapshot.gateway_addresses.into_iter().collect::<Vec<_>>();
        let name = format!("probe-{}", ulid::Ulid::new().to_string().to_lowercase());
        let job = self
            .installation
            .probe(None, &name, &addresses)
            .map_err(refused)?;
        self.run_probe(&job).await?;
        self.isolated().await
    }

    async fn run_probe(&self, job: &Object) -> Result<(), TargetError> {
        let started = admission::fresh(&self.client, job).await?;
        let proof = async {
            loop {
                let live = admission::read(&self.client, job).await?;
                if uid(&started)? != uid(&live)?
                    || live["status"]["failed"].as_u64().unwrap_or_default() > 0
                {
                    return Err(invalid("private network not proven by this attempt"));
                }
                if let Some(conditions) = live["status"]["conditions"].as_array() {
                    if conditions
                        .iter()
                        .any(|c| c["type"] == "Failed" && c["status"] == "True")
                    {
                        return Err(invalid("private network test failed"));
                    }
                    if live["status"]["succeeded"] == 1
                        && conditions
                            .iter()
                            .any(|c| c["type"] == "Complete" && c["status"] == "True")
                    {
                        return completed_probe(&self.client, job, &started).await;
                    }
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), proof)
            .await
            .map_err(|_| waiting("private network test timed out"))?
    }
}
