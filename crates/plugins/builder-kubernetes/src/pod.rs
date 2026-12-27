//! A build's objects in the cluster (decision 6): one pod and the Secret holding its job.
//!
//! The pod has two containers:
//!
//! - **`buildkitd`**, a native sidecar (an init container that keeps running): `BuildKit` rootless
//!   (`moby/buildkit:…-rootless`, by digest), without a process sandbox, with seccomp and
//!   `AppArmor` unconfined as rootless `BuildKit` needs. It listens on the pod's loopback only, and
//!   its startup probe holds the build step back until it answers.
//! - **`step`**: the client image (`ever-one-builder`) running `ever-one build-step` as
//!   [`STEP_UID`], every capability dropped and no privilege to gain. It reads the job from the
//!   Secret's file, keeps credentials in a memory-backed folder, and prints its events.
//!
//! The pod never mounts a service account token, runs at most the job's timeout
//! (`activeDeadlineSeconds`), and lands on a node of the job's first platform's architecture. The
//! Secret is created after the pod and owned by it, so both go together.

use ever_one_build_api::BuildJob;
use serde_json::{Value, json};

/// The user the build step runs as (`one` in One's images, as on a node).
pub const STEP_UID: u32 = 10_001;
/// The user rootless `BuildKit` runs as (its image's).
pub const BUILDKIT_UID: u32 = 1_000;
/// Where `BuildKit` listens: the pod's loopback, which only its own containers share.
pub const BUILDKIT_ADDR: &str = "tcp://127.0.0.1:1234";
/// The job file's folder in the step.
pub const JOB_DIR: &str = "/run/ever/build";
/// The job file's name (the Secret's key).
pub const JOB_FILE: &str = "job.json";
/// The step's memory-backed credentials folder.
pub const SECRETS_DIR: &str = "/run/ever/secrets";
/// The step's container.
pub const STEP: &str = "step";
/// The build's label (its id).
pub const LABEL_BUILD: &str = "ever.build";
/// The workspace's label.
pub const LABEL_WORKSPACE: &str = "one.ever.co/workspace";

/// The name of a build's pod and Secret: `ever-build-<id>`, in the letters a name allows.
#[must_use]
pub fn name(build: &str) -> String {
    format!(
        "ever-build-{}",
        build.to_ascii_lowercase().replace('_', "-")
    )
}

/// The architecture a node of `job`'s first platform reports (`kubernetes.io/arch`).
fn arch(job: &BuildJob) -> Option<String> {
    job.platforms.first().map(|p| p.architecture().to_owned())
}

/// The pod of `job`, running `client` and `buildkit`.
#[must_use]
pub fn pod(job: &BuildJob, namespace: &str, client: &str, buildkit: &str) -> Value {
    let name = name(&job.build_id);
    let mut limits = serde_json::Map::new();
    if let Some(cpus) = job.limits.cpus {
        limits.insert("cpu".into(), json!(cpus.to_string()));
    }
    if let Some(memory) = job.limits.memory_mib {
        limits.insert("memory".into(), json!(format!("{memory}Mi")));
    }
    let mut spec = json!({
        "restartPolicy": "Never",
        "activeDeadlineSeconds": job.limits.timeout_secs.max(1),
        "automountServiceAccountToken": false,
        "enableServiceLinks": false,
        "securityContext": { "fsGroup": STEP_UID, "runAsNonRoot": true },
        "initContainers": [{
            "name": "buildkitd",
            "image": buildkit,
            "imagePullPolicy": "IfNotPresent",
            "restartPolicy": "Always",
            "args": ["--addr", BUILDKIT_ADDR, "--oci-worker-no-process-sandbox"],
            "securityContext": {
                "runAsUser": BUILDKIT_UID,
                "runAsGroup": BUILDKIT_UID,
                "seccompProfile": { "type": "Unconfined" },
                "appArmorProfile": { "type": "Unconfined" },
            },
            "startupProbe": {
                "exec": { "command": ["buildctl", "--addr", BUILDKIT_ADDR, "debug", "workers"] },
                "periodSeconds": 2,
                "failureThreshold": 60,
            },
            "resources": { "limits": Value::Object(limits) },
            "volumeMounts": [{ "name": "buildkit-state", "mountPath": "/home/user/.local/share/buildkit" }],
        }],
        "containers": [{
            "name": STEP,
            "image": client,
            "imagePullPolicy": "IfNotPresent",
            "args": ["build-step"],
            "env": [
                { "name": "EVER_BUILD_JOB", "value": format!("{JOB_DIR}/{JOB_FILE}") },
                { "name": "BUILDKIT_HOST", "value": BUILDKIT_ADDR },
            ],
            "securityContext": {
                "runAsUser": STEP_UID,
                "runAsGroup": STEP_UID,
                "allowPrivilegeEscalation": false,
                "capabilities": { "drop": ["ALL"] },
                "seccompProfile": { "type": "RuntimeDefault" },
            },
            "volumeMounts": [
                { "name": "job", "mountPath": JOB_DIR, "readOnly": true },
                { "name": "secrets", "mountPath": SECRETS_DIR },
            ],
        }],
        "volumes": [
            { "name": "job", "secret": { "secretName": name, "defaultMode": 0o440 } },
            { "name": "secrets", "emptyDir": { "medium": "Memory", "sizeLimit": "16Mi" } },
            { "name": "buildkit-state", "emptyDir": {} },
        ],
    });
    if let Some(arch) = arch(job) {
        spec["nodeSelector"] = json!({ "kubernetes.io/arch": arch });
    }
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": name,
            "namespace": namespace,
            "labels": {
                LABEL_BUILD: job.build_id,
                LABEL_WORKSPACE: job.workspace.to_string(),
                "one.ever.co/managed": "true",
            },
        },
        "spec": spec,
    })
}

/// The Secret holding `job` (its credentials and secrets included), owned by the pod `uid`.
///
/// # Errors
/// A job that does not serialize.
pub fn secret(job: &BuildJob, namespace: &str, uid: &str) -> Result<Value, String> {
    let text = serde_json::to_string(job).map_err(|e| format!("the job: {e}"))?;
    Ok(json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "type": "Opaque",
        "metadata": {
            "name": name(&job.build_id),
            "namespace": namespace,
            "labels": { LABEL_BUILD: job.build_id, "one.ever.co/managed": "true" },
            "ownerReferences": [{
                "apiVersion": "v1",
                "kind": "Pod",
                "name": name(&job.build_id),
                "uid": uid,
            }],
        },
        "stringData": { JOB_FILE: text },
    }))
}
