//! `runner-k8s` — each job a Kubernetes Job (spec 001 D4: the hosted default).
//!
//! Talks to the API server directly (in-cluster service account: token + CA from
//! `/var/run/secrets/kubernetes.io/serviceaccount`). Per job: a Secret with the job's environment,
//! then a Job (`envFrom` that Secret) running `ever-one runner` in the runner image, with a hard
//! deadline, TTL cleanup and the Secret owned by the Job so both go together. Needs RBAC on Jobs and
//! Secrets in its namespace only. Config: `namespace` (default: the pod's), `image`,
//! `deadline_minutes` (default 240), `cpu`/`memory` limits, `service_account`, `node_selector`.
//! Outside a cluster, `api_server` names the API server, with the token in `ONE_K8S_TOKEN` and,
//! when its certificate is not signed by a public CA, the cluster CA in `ONE_K8S_CA_CERT` (PEM).

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_core::OneError;
#[cfg(test)]
use ever_one_k8s_apply::connect::cluster_ca;
use ever_one_k8s_apply::{Body, Client};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use ever_one_runner_api::{EndedReason, JobHandle, JobSpec, JobState, Runner, Runners};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("runner-k8s"),
    name: "Kubernetes runner",
    version: "0.1.0",
    description: "Runs each console session or job as a Kubernetes Job.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["kubernetes.default.svc"],
    env: &[
        "ONE_K8S_TOKEN",
        "ONE_K8S_CA_CERT",
        "KUBERNETES_SERVICE_HOST",
        "KUBERNETES_SERVICE_PORT",
    ],
    storage: &[],
};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    namespace: Option<String>,
    image: Option<String>,
    deadline_minutes: Option<i64>,
    cpu: Option<String>,
    memory: Option<String>,
    service_account: Option<String>,
    node_selector: Option<BTreeMap<String, String>>,
    /// API server override (outside a cluster, e.g. for tests); the token then comes from
    /// `ONE_K8S_TOKEN`, and a cluster CA the public roots don't cover from `ONE_K8S_CA_CERT`
    /// (PEM), as the in-cluster path trusts the service account's `ca.crt`.
    api_server: Option<String>,
}

/// The runner.
#[derive(Clone)]
pub struct K8s {
    http: reqwest::Client,
    api: String,
    token: String,
    namespace: String,
    image: String,
    deadline_secs: i64,
    cpu: Option<String>,
    memory: Option<String>,
    service_account: Option<String>,
    node_selector: Option<BTreeMap<String, String>>,
}

fn upstream(e: impl std::fmt::Display) -> OneError {
    OneError::Upstream {
        service: "kubernetes".into(),
        message: e.to_string(),
    }
}

/// `ever-one-job-<ref>` with only `[a-z0-9-]`, at most 63 characters.
fn job_name(job_ref: &str) -> String {
    let safe: String = job_ref
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let name = format!("ever-one-job-{safe}");
    name.chars()
        .take(63)
        .collect::<String>()
        .trim_end_matches('-')
        .to_owned()
}

/// A Job's status → lifecycle and readiness (R102). `active` counts Pending pods too (an image
/// still pulling), so readiness is the Job's `ready` count: its pods that passed readiness
/// (`JobReadyPods`, on by default since Kubernetes 1.24, GA in 1.29). An older cluster that does
/// not report `ready` at all falls back to `active`.
fn map_job_status(body: &Value) -> (JobState, Option<EndedReason>, bool) {
    let n = |p: &str| body.pointer(p).and_then(Value::as_i64).unwrap_or(0);
    if n("/status/succeeded") > 0 {
        (JobState::Ended, Some(EndedReason::Completed), false)
    } else if n("/status/failed") > 0 {
        (JobState::Ended, Some(EndedReason::Crashed), false)
    } else if n("/status/active") > 0 {
        let ready = body
            .pointer("/status/ready")
            .and_then(Value::as_i64)
            .is_none_or(|ready| ready > 0);
        (JobState::Running, None, ready)
    } else {
        (JobState::Starting, None, false)
    }
}

/// The API's answer to deleting a Job → whether it is stopped. A Job that is not there is; any
/// other refusal (an expired token, a missing permission, an API error) leaves it running and is
/// an error.
fn deleted(status: reqwest::StatusCode, body: &Value) -> Result<(), OneError> {
    if status.is_success() || status == reqwest::StatusCode::NOT_FOUND {
        Ok(())
    } else {
        Err(upstream(format!("delete job: {status} {body}")))
    }
}

impl K8s {
    /// The Job manifest (pure, so it can be tested).
    fn job_manifest(&self, name: &str, spec: &JobSpec) -> Value {
        let mut resources = json!({});
        if self.cpu.is_some() || self.memory.is_some() {
            let mut limits = serde_json::Map::new();
            if let Some(c) = &self.cpu {
                limits.insert("cpu".into(), json!(c));
            }
            if let Some(m) = &self.memory {
                limits.insert("memory".into(), json!(m));
            }
            resources = json!({ "limits": limits, "requests": limits });
        }
        let mut pod = json!({
            "restartPolicy": "Never",
            "automountServiceAccountToken": false,
            "securityContext": { "runAsNonRoot": true, "runAsUser": 10001, "runAsGroup": 10001, "fsGroup": 10001, "seccompProfile": { "type": "RuntimeDefault" } },
            "containers": [{
                "name": "runner",
                "image": self.image,
                "args": ["runner"],
                "envFrom": [{ "secretRef": { "name": name } }],
                "resources": resources,
                "securityContext": { "allowPrivilegeEscalation": false, "capabilities": { "drop": ["ALL"] } },
            }],
        });
        if let Some(sa) = &self.service_account {
            pod["serviceAccountName"] = json!(sa);
        }
        if let Some(sel) = &self.node_selector {
            pod["nodeSelector"] = json!(sel);
        }
        json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {
                "name": name,
                "labels": { "app.kubernetes.io/managed-by": "ever-one", "ever-one/kind": spec.kind },
            },
            "spec": {
                "backoffLimit": 0,
                "activeDeadlineSeconds": self.deadline_secs,
                "ttlSecondsAfterFinished": 600,
                "template": { "metadata": { "labels": { "app.kubernetes.io/managed-by": "ever-one" } }, "spec": pod },
            },
        })
    }

    /// The shared client over this runner's connection.
    fn kube(&self) -> Client {
        Client::new(self.http.clone(), self.api.clone(), self.token.clone())
    }

    /// One request: the status and the body as JSON (`Null` when it is not JSON).
    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Body<'_>,
    ) -> Result<(reqwest::StatusCode, Value), OneError> {
        let answer = self.kube().call(method, path, body).await?;
        Ok((answer.status, answer.json()))
    }
}

#[async_trait]
impl Runner for K8s {
    fn id(&self) -> &'static str {
        "k8s"
    }

    async fn start(&self, spec: &JobSpec) -> Result<JobHandle, OneError> {
        let name = job_name(&spec.job_ref);
        let ns = &self.namespace;
        // 1. The Secret with the job's environment.
        let data: BTreeMap<String, String> = spec
            .env
            .iter()
            .map(|(k, v)| (k.clone(), STANDARD.encode(v)))
            .collect();
        let secret = json!({
            "apiVersion": "v1", "kind": "Secret",
            "metadata": { "name": name, "labels": { "app.kubernetes.io/managed-by": "ever-one" } },
            "type": "Opaque", "data": data,
        });
        let (status, body) = self
            .send(
                Method::POST,
                &format!("/api/v1/namespaces/{ns}/secrets"),
                Body::Json(&secret),
            )
            .await?;
        if !status.is_success() && status.as_u16() != 409 {
            return Err(upstream(format!("create secret: {status} {body}")));
        }
        // 2. The Job (409 = already started: idempotent).
        let (status, body) = self
            .send(
                Method::POST,
                &format!("/apis/batch/v1/namespaces/{ns}/jobs"),
                Body::Json(&self.job_manifest(&name, spec)),
            )
            .await?;
        if !status.is_success() && status.as_u16() != 409 {
            return Err(upstream(format!("create job: {status} {body}")));
        }
        // 3. The Job owns the Secret, so cleanup takes both.
        if let Some(uid) = body.pointer("/metadata/uid").and_then(Value::as_str) {
            let patch = json!({ "metadata": { "ownerReferences": [{ "apiVersion": "batch/v1", "kind": "Job", "name": name, "uid": uid }] } });
            let _ = self
                .send(
                    Method::PATCH,
                    &format!("/api/v1/namespaces/{ns}/secrets/{name}"),
                    Body::MergePatch(&patch),
                )
                .await;
        }
        Ok(JobHandle::new(name, "k8s", JobState::Starting, None))
    }

    async fn status(&self, id: &str) -> Result<JobHandle, OneError> {
        let (status, body) = self
            .send(
                Method::GET,
                &format!("/apis/batch/v1/namespaces/{}/jobs/{id}", self.namespace),
                Body::None,
            )
            .await?;
        if status.as_u16() == 404 {
            return Ok(JobHandle::new(
                id,
                "k8s",
                JobState::Ended,
                Some(EndedReason::Closed),
            ));
        }
        let (state, ended_reason, ready) = map_job_status(&body);
        Ok(JobHandle::new(id, "k8s", state, ended_reason).ready_when(ready))
    }

    async fn end(&self, id: &str, _reason: EndedReason) -> Result<(), OneError> {
        let (status, body) = self
            .send(
                Method::DELETE,
                &format!("/apis/batch/v1/namespaces/{}/jobs/{id}", self.namespace),
                Body::Json(&json!({ "propagationPolicy": "Background" })),
            )
            .await?;
        deleted(status, &body)
    }
}

/// The plugin.
#[derive(Default)]
pub struct K8sRunnerPlugin {
    runner: OnceLock<K8s>,
}

impl K8sRunnerPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for K8sRunnerPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let s: Settings = if cx.config().is_null() {
            Settings::default()
        } else {
            serde_json::from_value(cx.config().clone())
                .map_err(|e| PluginError::config(MANIFEST.id, e))?
        };
        let env = |name: &str| ever_one_plugin_api::env::var(&crate::MANIFEST, name).ok();
        let Some(connection) = ever_one_k8s_apply::connect::resolve(s.api_server.as_deref(), &env)
            .map_err(|e| PluginError::init(MANIFEST.id, e))?
        else {
            tracing::info!("runner-k8s: not in a cluster and no api_server configured; dormant");
            return Ok(());
        };
        if connection.ca_env_ignored {
            tracing::warn!(
                "runner-k8s: ONE_K8S_CA_CERT applies only with api_server; in a cluster the service account's ca.crt is trusted"
            );
        }
        // R14: only the cluster: in-cluster `kubernetes.default.svc`, or the configured API server.
        let mut builder = ever_one_outbound::builder(&MANIFEST, s.api_server.iter())
            .timeout(std::time::Duration::from_secs(20));
        for cert in connection.roots {
            builder = builder.add_root_certificate(cert);
        }
        let namespace = s
            .namespace
            .clone()
            .or(connection.namespace)
            .unwrap_or_else(|| "default".into());
        let (api, token) = (connection.api, connection.token);
        let runner = K8s {
            http: builder
                .build()
                .map_err(|e| PluginError::init(MANIFEST.id, e))?,
            api: api.trim_end_matches('/').to_owned(),
            token,
            namespace,
            image: s
                .image
                .unwrap_or_else(|| "ghcr.io/ever-co/ever-one-runner:latest".into()),
            deadline_secs: s.deadline_minutes.unwrap_or(240) * 60,
            cpu: s.cpu,
            memory: s.memory,
            service_account: s.service_account,
            node_selector: s.node_selector,
        };
        cx.resources()
            .require::<Runners>(MANIFEST.id)?
            .register(Arc::new(runner.clone()));
        let _ = self.runner.set(runner);
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]
    use std::collections::BTreeMap;

    use ever_one_runner_api::{EndedReason, JobHandle, JobSpec, JobState};
    use serde_json::json;

    use super::{K8s, cluster_ca, deleted, job_name, map_job_status};

    /// A throwaway self-signed certificate, for parsing only.
    const TEST_CA: &str = "-----BEGIN CERTIFICATE-----\nMIIBjDCCATOgAwIBAgIUCqPnNtk2HVfju7kgcopfbZimGAUwCgYIKoZIzj0EAwIw\nGzEZMBcGA1UEAwwQY2xvYy1vbmUtdGVzdC1jYTAgFw0yNjEwMjMwNDA5MjJaGA8y\nMTI2MDkyOTA0MDkyMlowGzEZMBcGA1UEAwwQY2xvYy1vbmUtdGVzdC1jYTBZMBMG\nByqGSM49AgEGCCqGSM49AwEHA0IABMihxxffxs6zyJbsG446zPSmUlb5wuKvnvjz\noUdil5ZICEvCkxD/IVn4/x3HWp9vSqt2BW1dEwQ60PASG3GY21mjUzBRMB0GA1Ud\nDgQWBBTv2xDxrQTYrinJzLT/XfkA9HQKHDAfBgNVHSMEGDAWgBTv2xDxrQTYrinJ\nzLT/XfkA9HQKHDAPBgNVHRMBAf8EBTADAQH/MAoGCCqGSM49BAMCA0cAMEQCIDKc\npv9SVlC+aGVpSzwxbM39rOHJqMJPzObMIHqW4XWPAiBPOzq6TsDrkp1629JorkfN\nWALuuE08a02WADS06cTIXg==\n-----END CERTIFICATE-----\n";

    #[test]
    fn a_cluster_ca_must_be_a_pem_certificate() {
        let error = cluster_ca(b"", "ONE_K8S_CA_CERT").unwrap_err();
        assert!(error.contains("ONE_K8S_CA_CERT"), "{error}");
        assert!(cluster_ca(b"not a certificate", "ONE_K8S_CA_CERT").is_err());
        assert_eq!(cluster_ca(TEST_CA.as_bytes(), "x").unwrap().len(), 1);
        let bundle = format!("{TEST_CA}{TEST_CA}");
        assert_eq!(
            cluster_ca(bundle.as_bytes(), "x").unwrap().len(),
            2,
            "a bundle adds each"
        );
    }

    #[test]
    fn a_job_is_ready_when_its_pod_is() {
        let handle = |body: serde_json::Value| {
            let (state, reason, ready) = map_job_status(&body);
            JobHandle::new("j", "k8s", state, reason).ready_when(ready)
        };
        let pulling = handle(json!({ "status": { "active": 1, "ready": 0 } }));
        assert_eq!((pulling.state, pulling.ready), (JobState::Running, false));
        let ready = handle(json!({ "status": { "active": 1, "ready": 1 } }));
        assert_eq!((ready.state, ready.ready), (JobState::Running, true));
        // A cluster without `JobReadyPods` reports no `ready`: `active` is all there is.
        let old = handle(json!({ "status": { "active": 1 } }));
        assert_eq!((old.state, old.ready), (JobState::Running, true));
        let queued = handle(json!({ "status": {} }));
        assert_eq!((queued.state, queued.ready), (JobState::Starting, false));
        let done = handle(json!({ "status": { "succeeded": 1, "ready": 0 } }));
        assert_eq!(
            (done.state, done.ended_reason, done.ready),
            (JobState::Ended, Some(EndedReason::Completed), false)
        );
        let failed = handle(json!({ "status": { "failed": 1 } }));
        assert_eq!(failed.ended_reason, Some(EndedReason::Crashed));
    }

    #[test]
    fn a_job_the_api_did_not_delete_is_not_stopped() {
        use reqwest::StatusCode;
        let answer = json!({ "kind": "Status" });
        for stopped in [StatusCode::OK, StatusCode::ACCEPTED, StatusCode::NOT_FOUND] {
            assert!(deleted(stopped, &answer).is_ok(), "{stopped}");
        }
        for running in [
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
        ] {
            assert!(deleted(running, &answer).is_err(), "{running}");
        }
    }

    #[test]
    fn jobs_are_locked_down_and_bounded() {
        let k = K8s {
            http: reqwest::Client::new(),
            api: "https://k".into(),
            token: String::new(),
            namespace: "ever-one-dev".into(),
            image: "img".into(),
            deadline_secs: 3600,
            cpu: Some("1".into()),
            memory: None,
            service_account: None,
            node_selector: None,
        };
        let spec = JobSpec {
            kind: "console".into(),
            job_ref: "01ABC".into(),
            data_repo: None,
            env: BTreeMap::new(),
            payload: serde_json::Value::Null,
        };
        let name = job_name(&spec.job_ref);
        assert_eq!(name, "ever-one-job-01abc");
        let m = k.job_manifest(&name, &spec);
        assert_eq!(m["spec"]["activeDeadlineSeconds"], 3600);
        assert_eq!(m["spec"]["backoffLimit"], 0);
        let pod = &m["spec"]["template"]["spec"];
        assert_eq!(pod["automountServiceAccountToken"], false);
        assert_eq!(
            pod["containers"][0]["envFrom"][0]["secretRef"]["name"],
            name
        );
        assert_eq!(
            pod["containers"][0]["securityContext"]["allowPrivilegeEscalation"],
            false
        );
        assert_eq!(job_name(&"x".repeat(100)).len(), 63);
    }
}
