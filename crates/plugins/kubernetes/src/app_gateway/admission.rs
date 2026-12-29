//! Kubernetes policies are additive. Creating a narrow policy beside a broad one
//! does not isolate a workload. Also verify the actual selectors, route backends
//! and admitted pod templates, including fields injected by a mutating webhook.

use ever_one_k8s_apply::{Body, Client, KubeError};
use ever_one_k8s_render::objects::{Object, collection_path};
use ever_one_k8s_render::{app_gateway::Candidate, policy};
use reqwest::Method;
use serde_json::{Value, json};

use super::{TargetError, invalid, waiting};
use crate::adapter::drifted;

pub(super) fn api(error: &KubeError) -> TargetError {
    // Do not include an admission response, a manifest or the credential in logs.
    match error.status().map(|status| status.as_u16()) {
        None => TargetError::Unreachable("private app cluster API is unreachable".into()),
        Some(409 | 429 | 500..=599) => waiting("private app cluster API needs a retry"),
        Some(_) => invalid("private app cluster API refused the request"),
    }
}

fn absent_or(value: &Value, expected: &str) -> bool {
    value.is_null() || value == expected
}

fn private_service(live: &Value) -> bool {
    live["type"] == "ClusterIP"
        && live["selector"]
            .as_object()
            .is_some_and(|labels| !labels.is_empty())
        && live["externalIPs"].is_null()
        && live["externalName"].is_null()
        && live["loadBalancerIP"].is_null()
        && live["ports"]
            .as_array()
            .is_some_and(|ports| !ports.is_empty() && ports.iter().all(|p| p["nodePort"].is_null()))
        && live["clusterIP"] != "None"
        && live["publishNotReadyAddresses"] != true
}

fn exact_route(spec: &Value) -> bool {
    let parent = &spec["parentRefs"][0];
    let rule = &spec["rules"][0];
    let backend = &rule["backendRefs"][0];
    let matcher = &rule["matches"][0];
    absent_or(&parent["group"], "gateway.networking.k8s.io")
        && absent_or(&parent["kind"], "Gateway")
        && parent["port"].is_null()
        && absent_or(&backend["kind"], "Service")
        && absent_or(&backend["group"], "")
        && (backend["weight"].is_null() || backend["weight"] == 1)
        && backend["filters"].is_null()
        && rule["filters"].is_null()
        && matcher["method"].is_null()
        && matcher["headers"].is_null()
        && matcher["queryParams"].is_null()
}

fn no_proxy_overrides(actual: &Value, expected: &Value) -> bool {
    actual["metadata"]["annotations"]
        .as_object()
        .is_none_or(|annotations| {
            annotations
                .iter()
                .all(|(name, value)| expected["metadata"]["annotations"][name] == *value)
        })
}

pub(super) fn safe_pod(pod: &Value, expected: &Value) -> bool {
    if pod["hostNetwork"] == true
        || pod["hostPID"] == true
        || pod["hostIPC"] == true
        || pod["automountServiceAccountToken"] != false
        || !pod["initContainers"].is_null()
        || !pod["ephemeralContainers"].is_null()
        || !pod["hostAliases"].is_null()
        || !absent_or(&pod["dnsPolicy"], "ClusterFirst")
        || !pod["dnsConfig"].is_null()
        || !absent_or(&pod["serviceAccountName"], "default")
        || pod["volumes"].as_array().map_or(0, Vec::len)
            != expected["volumes"].as_array().map_or(0, Vec::len)
        || drifted(pod, expected).is_some()
    {
        return false;
    }
    pod["containers"].as_array().is_some_and(|containers| {
        containers.iter().enumerate().all(|(index, c)| {
            let planned = &expected["containers"][index];
            c["securityContext"]["privileged"] != true
                && c["securityContext"]["capabilities"]["add"].is_null()
                && c["envFrom"].is_null()
                && c["lifecycle"].is_null()
                && c["command"] == planned["command"]
                && c["args"] == planned["args"]
                && c["env"].as_array().map_or(0, Vec::len)
                    == planned["env"].as_array().map_or(0, Vec::len)
                && c["volumeMounts"].as_array().map_or(0, Vec::len)
                    == planned["volumeMounts"].as_array().map_or(0, Vec::len)
                && c["ports"].as_array().is_none_or(|ports| {
                    ports
                        .iter()
                        .all(|p| p["hostPort"].is_null() && p["hostIP"].is_null())
                })
        })
    })
}

pub(super) fn verify(object: &Object, live: &Value) -> Result<(), TargetError> {
    let expected = &object.body;
    let desired = &expected["spec"];
    let actual = &live["spec"];
    let valid = match object.info.kind {
        "NetworkPolicy" | "ReferenceGrant" => actual == desired,
        "Service" => private_service(actual) && actual["selector"] == desired["selector"],
        "HTTPRoute" => exact_route(actual) && no_proxy_overrides(live, expected),
        "Ingress" => {
            actual["defaultBackend"].is_null()
                && actual == desired
                && no_proxy_overrides(live, expected)
        }
        "Deployment" | "Job" => safe_pod(&actual["template"]["spec"], &desired["template"]["spec"]),
        "RoleBinding" => {
            live["roleRef"] == expected["roleRef"] && live["subjects"] == expected["subjects"]
        }
        "Namespace" | "ConfigMap" | "PodDisruptionBudget" | "LimitRange" => true,
        _ => false,
    };
    if !valid
        || !live["metadata"]["deletionTimestamp"].is_null()
        || drifted(live, expected).is_some()
    {
        return Err(invalid(&format!(
            "private {} differs from its reviewed manifest",
            object.info.kind
        )));
    }
    Ok(())
}

pub(super) async fn read(client: &Client, object: &Object) -> Result<Value, TargetError> {
    let live = client
        .get(&object.path())
        .await
        .map_err(|e| api(&e))?
        .ok_or_else(|| waiting("private manifest missing"))?;
    verify(object, &live)?;
    Ok(live)
}

async fn create(client: &Client, object: &Object, review: bool) -> Result<Value, TargetError> {
    let mut path = collection_path(object.info, object.namespace.as_deref());
    if review {
        path.push_str("?dryRun=All");
    }
    let answer = client
        .call(Method::POST, &path, Body::Json(&object.body))
        .await
        .map_err(|e| api(&e))?;
    if !answer.status.is_success() {
        return Err(match answer.status.as_u16() {
            409 | 429 | 500..=599 => waiting("private manifest creation needs a retry"),
            _ => invalid(&format!(
                "cluster admission refused private {}",
                object.info.kind
            )),
        });
    }
    let live = answer.json();
    verify(object, &live)?;
    Ok(live)
}

/// A random Job name is deliberately never adopted, even during a retry.
pub(super) async fn fresh(client: &Client, object: &Object) -> Result<Value, TargetError> {
    create(client, object, true).await?;
    create(client, object, false).await
}

pub(super) async fn ensure(client: &Client, object: &Object) -> Result<(), TargetError> {
    if let Some(live) = client.get(&object.path()).await.map_err(|e| api(&e))? {
        return verify(object, &live);
    }
    fresh(client, object).await?;
    Ok(())
}

pub(super) async fn only_policy(client: &Client, object: &Object) -> Result<(), TargetError> {
    let path = collection_path(object.info, object.namespace.as_deref());
    let policies = client.list(&path, "", 2).await.map_err(|e| api(&e))?;
    if policies.cut || policies.items.len() != 1 {
        return Err(invalid(
            "a private namespace must have exactly its reviewed NetworkPolicy",
        ));
    }
    verify(object, &policies.items[0])?;
    // A second Service selecting these pods can offer a host or public port even
    // if the canonical one remains a ClusterIP. Include older retained releases.
    let ns = object
        .namespace
        .as_deref()
        .ok_or_else(|| invalid("missing private namespace"))?;
    let services = client
        .list(&format!("/api/v1/namespaces/{ns}/services"), "", 512)
        .await
        .map_err(|e| api(&e))?;
    if services.cut || services.items.iter().any(|s| !private_service(&s["spec"])) {
        return Err(invalid(
            "the private namespace has an exposed or unverified Service",
        ));
    }
    Ok(())
}

/// The attached credential must be the account in the access manifest. Never
/// create a role binding for some other account on an operator's cluster.
pub(super) async fn account(client: &Client) -> Result<(), TargetError> {
    let review = json!({"apiVersion":"authentication.k8s.io/v1","kind":"SelfSubjectReview"});
    let answer = client
        .call(
            Method::POST,
            "/apis/authentication.k8s.io/v1/selfsubjectreviews",
            Body::Json(&review),
        )
        .await
        .map_err(|e| api(&e))?;
    let name = format!(
        "system:serviceaccount:{}:{}",
        crate::rbac::SYSTEM_NAMESPACE,
        crate::rbac::SERVICE_ACCOUNT
    );
    if !answer.status.is_success() || answer.json()["status"]["userInfo"]["username"] != name {
        return Err(invalid(
            "the private deployment needs the attached One service account",
        ));
    }
    Ok(())
}

/// Count the retained immutable revisions together. A private release cannot
/// introduce an autoscaler, volume, job or operator instance.
pub(super) async fn limits(
    client: &Client,
    candidate: &Candidate,
    limits: bool,
    quota: bool,
) -> Result<(), TargetError> {
    let ns = &candidate.namespace.name;
    if limits {
        let range = Object::from_body(policy::limit_range(ns))
            .ok_or_else(|| invalid("invalid app limit range"))?;
        ensure(client, &range).await?;
    }
    if !quota {
        return Ok(());
    }
    let next = candidate
        .resources
        .iter()
        .find(|r| r.info.kind == "Deployment")
        .ok_or_else(|| invalid("missing private deployment"))?;
    let list = client
        .list(&collection_path(next.info, Some(ns)), "", 512)
        .await
        .map_err(|e| api(&e))?;
    if list.cut {
        return Err(invalid("too many revisions to size the private quota"));
    }
    let mut deployments = list.items;
    if let Some(previous) = deployments
        .iter()
        .find(|d| d["metadata"]["name"] == next.name)
    {
        verify(next, previous)?;
    } else {
        deployments.push(next.body.clone());
    }
    let body = policy::resource_quota(ns, &policy::quota_totals(&deployments, &[], &[]), limits);
    let path = format!(
        "/api/v1/namespaces/{ns}/resourcequotas/{}",
        policy::RESOURCE_QUOTA
    );
    for dry_run in [true, false] {
        let accepted = client
            .apply_with(
                &path,
                &body,
                ever_one_k8s_apply::ApplyOpts {
                    force: false,
                    dry_run,
                },
            )
            .await
            .map_err(|e| api(&e))?;
        let hard = &accepted["spec"]["hard"];
        if hard["services.nodeports"] != "0"
            || hard["services.loadbalancers"] != "0"
            || hard["pods"] != body["spec"]["hard"]["pods"]
        {
            return Err(invalid(
                "private quota did not preserve Service and pod limits",
            ));
        }
    }
    Ok(())
}
