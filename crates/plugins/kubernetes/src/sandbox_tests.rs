//! Discovery and validation against a real cluster: the kube-sandbox (`tools/kube-sandbox`).
//! Skipped with a message unless `KUBE_SANDBOX_ENV` names a sandbox's `sandbox.env`.
//!
//! A-H07-7 on a real API server: a service account bound to the published RBAC minus
//! `pods/exec` and `patch networkpolicies` is reported missing exactly those; the sandbox's
//! cluster-admin account passes as "broader than needed" (the control).

#![allow(clippy::print_stderr, reason = "a skipped test says why")]

use std::collections::BTreeMap;
use std::time::Duration;

use base64::Engine as _;
use ever_one_k8s_apply::kubeconfig::parse_hardened;
use ever_one_k8s_apply::{Body, Client};
use reqwest::Method;
use serde_json::{Value, json};

use crate::rbac::{
    CLUSTER_ROLE, RULES, Role, SERVICE_ACCOUNT, SYSTEM_NAMESPACE, Scope, WORKLOADS_ROLE,
};
use crate::{connection, discover, validate};

/// The sandbox's facts, or `None` (the test is skipped).
fn sandbox() -> Option<BTreeMap<String, String>> {
    let Ok(path) = std::env::var("KUBE_SANDBOX_ENV") else {
        eprintln!("skipped: KUBE_SANDBOX_ENV names no kube-sandbox (tools/kube-sandbox/up.sh)");
        return None;
    };
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    Some(
        text.lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.trim_matches('"').to_owned()))
            .collect(),
    )
}

fn kubeconfig(server: &str, ca_pem: &str, token: &str) -> String {
    format!(
        "apiVersion: v1\nkind: Config\ncontexts:\n- name: s\n  context: {{cluster: s, user: u}}\n\
         clusters:\n- name: s\n  cluster:\n    server: {server}\n    certificate-authority-data: {}\n\
         users:\n- name: u\n  user:\n    token: {token}\n",
        base64::engine::general_purpose::STANDARD.encode(ca_pem)
    )
}

async fn client_for(env: &BTreeMap<String, String>, token: &str) -> Client {
    let ca = std::fs::read_to_string(&env["KUBE_SANDBOX_CA_FILE"]).unwrap();
    let access = parse_hardened(
        &kubeconfig(&env["KUBE_SANDBOX_API_SERVER"], &ca, token),
        None,
    )
    .unwrap();
    // The sandbox listens on loopback.
    let pinned = connection::pin(&access, true).await.unwrap();
    connection::client(&pinned, &access.credential, Duration::from_secs(20)).unwrap()
}

fn admin_token(env: &BTreeMap<String, String>) -> String {
    std::fs::read_to_string(&env["KUBE_SANDBOX_TOKEN_FILE"])
        .unwrap()
        .trim()
        .to_owned()
}

/// The published RBAC as cluster objects, minus `drop` (`(verb, resource)`), for a service
/// account `account`: its two roles (named after it) and their bindings.
fn rbac_objects(account: &str, drop: &[(&str, &str)]) -> Vec<(String, Value)> {
    let rules = |role: Role| -> Vec<Value> {
        RULES
            .iter()
            .filter(|r| r.role == role)
            .flat_map(|rule| {
                rule.resources.iter().filter_map(move |resource| {
                    let verbs: Vec<&str> = rule
                        .verbs
                        .iter()
                        .copied()
                        .filter(|v| !drop.contains(&(*v, *resource)))
                        .collect();
                    (!verbs.is_empty()).then(|| {
                        let mut r = json!({ "apiGroups": [rule.group], "resources": [resource], "verbs": verbs });
                        if !rule.names.is_empty() {
                            r["resourceNames"] = json!(rule.names);
                        }
                        r
                    })
                })
            })
            .collect()
    };
    let subject =
        json!([{ "kind": "ServiceAccount", "name": account, "namespace": SYSTEM_NAMESPACE }]);
    let rbac = "/apis/rbac.authorization.k8s.io/v1";
    vec![
        (
            format!("/api/v1/namespaces/{SYSTEM_NAMESPACE}/serviceaccounts/{account}"),
            json!({ "apiVersion": "v1", "kind": "ServiceAccount",
                    "metadata": { "name": account, "namespace": SYSTEM_NAMESPACE } }),
        ),
        (
            format!("{rbac}/clusterroles/{CLUSTER_ROLE}"),
            json!({ "apiVersion": "rbac.authorization.k8s.io/v1", "kind": "ClusterRole",
                    "metadata": { "name": CLUSTER_ROLE }, "rules": rules(Role::Cluster) }),
        ),
        (
            format!("{rbac}/clusterroles/{WORKLOADS_ROLE}"),
            json!({ "apiVersion": "rbac.authorization.k8s.io/v1", "kind": "ClusterRole",
                    "metadata": { "name": WORKLOADS_ROLE }, "rules": rules(Role::Workloads) }),
        ),
        (
            format!("{rbac}/clusterrolebindings/{account}-cluster"),
            json!({ "apiVersion": "rbac.authorization.k8s.io/v1", "kind": "ClusterRoleBinding",
                    "metadata": { "name": format!("{account}-cluster") },
                    "roleRef": { "apiGroup": "rbac.authorization.k8s.io", "kind": "ClusterRole", "name": CLUSTER_ROLE },
                    "subjects": subject }),
        ),
        (
            format!("{rbac}/namespaces/{SYSTEM_NAMESPACE}/rolebindings/{account}-workloads"),
            json!({ "apiVersion": "rbac.authorization.k8s.io/v1", "kind": "RoleBinding",
                    "metadata": { "name": format!("{account}-workloads"), "namespace": SYSTEM_NAMESPACE },
                    "roleRef": { "apiGroup": "rbac.authorization.k8s.io", "kind": "ClusterRole", "name": WORKLOADS_ROLE },
                    "subjects": subject }),
        ),
    ]
}

/// A short-lived token for `account` (the `TokenRequest` API).
async fn token_for(admin: &Client, account: &str) -> String {
    let request = json!({ "apiVersion": "authentication.k8s.io/v1", "kind": "TokenRequest",
                          "spec": { "expirationSeconds": 600 } });
    let answer = admin
        .call(
            Method::POST,
            &format!("/api/v1/namespaces/{SYSTEM_NAMESPACE}/serviceaccounts/{account}/token"),
            Body::Json(&request),
        )
        .await
        .unwrap();
    assert!(answer.status.is_success(), "{}", answer.text());
    answer.json()["status"]["token"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn window() -> validate::Window {
    validate::Window {
        oldest: 34,
        newest: 37,
    }
}

#[tokio::test]
async fn the_sandbox_is_discovered_with_its_add_ons() {
    let Some(env) = sandbox() else { return };
    let client = client_for(&env, &admin_token(&env)).await;
    let facts = discover::discover(&client).await.unwrap();
    assert!(facts.minor >= 34, "{}", facts.version);
    assert!(facts.nodes_ready() >= 1);
    assert!(
        facts.nodes.iter().any(|n| n.managed),
        "a kind node takes workloads"
    );
    // The operators of the add-ons this sandbox was brought up with (`KUBE_SANDBOX_ADDONS`).
    let addons = env.get("KUBE_SANDBOX_ADDONS").cloned().unwrap_or_default();
    for (addon, operator) in [("cnpg", "cloudnative-pg"), ("gateway-api", "gateway-api")] {
        if addons.split_whitespace().any(|a| a == addon) {
            assert!(
                facts.operators.iter().any(|o| o == operator),
                "{operator}: {:?}",
                facts.operators
            );
        }
    }
    assert!(
        !facts.storage_classes.is_empty(),
        "kind brings a storage class"
    );
    let caps = discover::capabilities(&facts, None, None, false);
    assert!(caps.autoscaling, "metrics-server serves metrics.k8s.io");
    assert_eq!(caps.arch, ["x86_64"]);
}

#[tokio::test]
async fn validation_on_a_real_cluster_names_exactly_what_is_missing() {
    let Some(env) = sandbox() else { return };
    let admin = client_for(&env, &admin_token(&env)).await;
    let groups = discover::groups(&admin).await.unwrap();

    // The control: the sandbox's own account is cluster-admin.
    let report = validate::validate(&admin, window(), Scope::Cluster, &[], &groups)
        .await
        .unwrap();
    assert!(report.passes() && report.broader_than_needed, "{report:?}");

    // An account with the published RBAC minus three verbs.
    let account = format!("{SERVICE_ACCOUNT}-v{}", std::process::id());
    let objects = rbac_objects(
        &account,
        &[
            ("create", "pods/exec"),
            ("get", "pods/exec"),
            ("patch", "networkpolicies"),
        ],
    );
    for (path, object) in &objects {
        admin
            .apply(path, object)
            .await
            .unwrap_or_else(|e| panic!("{path}: {e}"));
    }
    let lacking = client_for(&env, &token_for(&admin, &account).await).await;
    let report = validate::validate(&lacking, window(), Scope::Cluster, &[], &groups).await;
    // Clean up before asserting.
    for (path, _) in objects.iter().rev() {
        let _ = admin.delete(path).await;
    }
    let report = report.unwrap();
    let missing: Vec<&str> = report
        .missing
        .iter()
        .map(|m| m.permission.as_str())
        .collect();
    assert_eq!(
        missing,
        [
            "create pods/exec",
            "get pods/exec",
            "patch networkpolicies.networking.k8s.io"
        ],
        "{report:?}"
    );
    assert!(!report.broader_than_needed);
}

/// A-H07-9 on a real cluster: every rendered pod passes Pod Security Admission `restricted` in a
/// server-side dry run; the same pod without decision 11's settings is refused (the control).
#[tokio::test]
async fn rendered_pods_pass_pod_security_restricted() {
    let Some(env) = sandbox() else { return };
    let admin = client_for(&env, &admin_token(&env)).await;
    let owner = ever_one_k8s_render::standard::Owner {
        workspace: "ws_psa".into(),
        project: "prj_psa".into(),
        environment: "env_psa".into(),
        resource: format!("res_psa{}", std::process::id()),
        instance: None,
    };
    let ns = format!("ever-one-psa-{}", std::process::id());
    let namespace = ever_one_k8s_render::standard::namespace(
        &ns,
        &owner,
        ever_one_k8s_render::standard::Security::Restricted,
    );
    admin
        .apply(&format!("/api/v1/namespaces/{ns}"), &namespace)
        .await
        .unwrap();
    let workload: ever_one_deploy_api::workload::Workload = serde_json::from_value(json!({
        "processes": [{
            "name": "web",
            "image": { "registry": env["KUBE_SANDBOX_REGISTRY"], "repository": "conformance",
                       "digest": env["KUBE_SANDBOX_IMAGE_V1"] },
            "ports": [{ "name": "http", "port": 8080 }],
            "replicas": 1,
        }]
    }))
    .unwrap();
    let cx = ever_one_k8s_render::standard::Context::new(&ns, owner);
    let set = ever_one_k8s_render::standard::render(&workload, &cx).unwrap();
    let template = set.of_kind("Deployment").next().unwrap().body["spec"]["template"].clone();
    let pod = |spec: Value| {
        json!({ "apiVersion": "v1", "kind": "Pod",
                "metadata": { "name": "psa-check", "namespace": ns, "labels": template["metadata"]["labels"] },
                "spec": spec })
    };
    let path = format!("/api/v1/namespaces/{ns}/pods/psa-check");
    let opts = ever_one_k8s_apply::ApplyOpts {
        force: true,
        dry_run: true,
    };
    let passed = admin
        .apply_with(&path, &pod(template["spec"].clone()), opts)
        .await;
    let mut loose = template["spec"].clone();
    loose.as_object_mut().unwrap().remove("securityContext");
    loose["containers"][0]
        .as_object_mut()
        .unwrap()
        .remove("securityContext");
    let refused = admin.apply_with(&path, &pod(loose), opts).await;
    let _ = admin.delete(&format!("/api/v1/namespaces/{ns}")).await;
    assert!(passed.is_ok(), "the rendered pod is refused: {passed:?}");
    let error = refused.unwrap_err();
    assert_eq!(error.status().map(|s| s.as_u16()), Some(403), "{error}");
    assert!(error.to_string().contains("PodSecurity"), "{error}");
}

/// Polls `path` until `done` holds for the object (or `None` when it never does in `seconds`).
async fn wait_for_object(
    client: &Client,
    path: &str,
    seconds: u64,
    done: impl Fn(&Value) -> bool,
) -> Option<Value> {
    for _ in 0..seconds {
        if let Ok(Some(found)) = client.get(path).await
            && done(&found)
        {
            return Some(found);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    None
}

/// What a one-shot `curl` pod prints when run with `args` in namespace `ns`: its output, which
/// ends with the `-w` line. `own` creates the namespace first and removes it after (a namespace
/// with no policy of Ever One's); otherwise the pod runs in an existing namespace, as a client of
/// that namespace (it passes Pod Security `restricted`).
async fn curl_in(
    admin: &Client,
    image: &str,
    ns: &str,
    own: bool,
    args: &[&str],
    tag: &str,
) -> String {
    if own {
        admin
            .apply(
                &format!("/api/v1/namespaces/{ns}"),
                &json!({ "apiVersion": "v1", "kind": "Namespace", "metadata": { "name": ns } }),
            )
            .await
            .unwrap();
    }
    let name = format!("curl-{tag}");
    let pod = json!({
        "apiVersion": "v1", "kind": "Pod",
        "metadata": { "name": name, "namespace": ns },
        "spec": {
            "restartPolicy": "Never",
            "automountServiceAccountToken": false,
            "securityContext": { "runAsNonRoot": true, "runAsUser": 100,
                                 "seccompProfile": { "type": "RuntimeDefault" } },
            "containers": [{
                "name": "curl", "image": image, "command": ["curl"], "args": args,
                "securityContext": { "allowPrivilegeEscalation": false, "readOnlyRootFilesystem": true,
                                     "capabilities": { "drop": ["ALL"] } },
            }],
        },
    });
    let path = format!("/api/v1/namespaces/{ns}/pods/{name}");
    admin.apply(&path, &pod).await.unwrap();
    let finished = wait_for_object(admin, &path, 180, |p| {
        matches!(p["status"]["phase"].as_str(), Some("Succeeded" | "Failed"))
    })
    .await;
    let log = admin
        .call(Method::GET, &format!("{path}/log"), Body::None)
        .await
        .map(|a| a.text())
        .unwrap_or_default();
    let _ = admin.delete(&path).await;
    if own {
        let _ = admin.delete(&format!("/api/v1/namespaces/{ns}")).await;
    }
    assert!(finished.is_some(), "the curl pod did not finish: {log}");
    log
}

/// A short tag that keeps a test's names apart from every other run's.
fn tag() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let count = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{:012x}{count:x}", nanos % (1 << 48))
}

/// Plans and applies `workload` for `subject` through the adapter, then waits until it runs.
async fn converge(
    adapter: &crate::adapter::KubernetesTarget,
    target: &ever_one_deploy_api::workload_target::TargetRow,
    subject: &ever_one_deploy_api::workload_target::Subject,
    workload: &ever_one_deploy_api::workload::Workload,
    key: &str,
) -> bool {
    use ever_one_deploy_api::workload_target::{IdempotencyKey, TargetCx, WorkloadTarget};
    let cx = TargetCx::new();
    let observed = adapter.observe(&cx, target, subject).await.unwrap();
    let plan = adapter
        .plan(&cx, target, workload, &observed)
        .await
        .unwrap();
    adapter
        .apply(&cx, target, &plan, IdempotencyKey::derived(key))
        .await
        .unwrap();
    for _ in 0..180 {
        if let Ok(o) = adapter.observe(&cx, target, subject).await
            && o.converged(workload)
        {
            return true;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    false
}

/// A-H07-11 on a real cluster: a route with a host gets its certificate from cert-manager through
/// the namespaced ACME issuer (the sandbox's test ACME server) and is served over HTTPS by the
/// ingress controller; destroying the resource removes the certificate's Secret. Without an
/// issuer the same route is refused at plan with the fix (the control).
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario on a real cluster: apply, issue, serve, the control, destroy"
)]
async fn a_route_with_a_host_is_served_over_https() {
    use std::sync::Arc;

    use ever_one_core::WorkspaceId;
    use ever_one_deploy_api::workload::Workload;
    use ever_one_deploy_api::workload_target::{
        IdempotencyKey, Observed, Subject, TargetCx, TargetError, WorkloadTarget,
    };
    use ever_one_k8s_render::{names, tls};

    let Some(sandbox) = crate::testing::Sandbox::from_env().await else {
        eprintln!("skipped: KUBE_SANDBOX_ENV names no kube-sandbox");
        return;
    };
    let (Some(domain), tls::Tls::NamespaceAcme(_)) = (sandbox.route_domain(), sandbox.tls()) else {
        eprintln!("skipped: the sandbox has no route domain or test ACME server");
        return;
    };
    let tag = &tag();
    let host = format!("tls-{tag}.{domain}");
    let (image, _) = sandbox.images();
    let workload: Workload = serde_json::from_value(json!({
        "processes": [{ "name": "web", "image": image, "replicas": 1,
                        "ports": [{ "name": "http", "port": 8080 }],
                        "probes": { "readiness": { "kind": "http", "port": "http", "path": "/ready" } } }],
        "routes": [{ "name": "web", "hosts": [host], "process": "web", "port": "http" }],
    }))
    .unwrap();
    let subject = Subject::new(
        WorkspaceId::new(),
        format!("prj_tls{tag}"),
        format!("env_tls{tag}"),
        format!("res_tls{tag}"),
    );
    let adapter = crate::adapter::KubernetesTarget::new(Arc::new(sandbox.clone()));
    let target = sandbox.target("tgt_sandbox_tls");
    // The controller routes to a Service only once a pod behind it is ready.
    let running = converge(
        &adapter,
        &target,
        &subject,
        &workload,
        &format!("tls:{tag}:apply"),
    )
    .await;

    let admin = sandbox.admin();
    let ns = names::namespace_name(&subject.project, &subject.environment, None, None);
    let secret = tls::secret_name(&names::child_name(
        &names::resource_name(&subject.resource),
        "route-web",
    ));
    let account = wait_for_object(
        admin,
        &format!(
            "/apis/cert-manager.io/v1/namespaces/{ns}/issuers/{}",
            tls::ACME_ISSUER
        ),
        120,
        ready,
    )
    .await;
    let certificate = wait_for_object(
        admin,
        &format!("/apis/cert-manager.io/v1/namespaces/{ns}/certificates/{secret}"),
        240,
        ready,
    )
    .await;
    let kept = admin
        .get(&format!("/api/v1/namespaces/{ns}/secrets/{secret}"))
        .await
        .unwrap();
    let served = curl_in(
        admin,
        &sandbox_env("KUBE_SANDBOX_CURL_IMAGE"),
        &format!("ever-one-tls-check-{tag}"),
        true,
        &[
            // `--fail`: a 404 while the controller has not picked the route up yet is retried.
            "-fskv",
            "--retry",
            "30",
            "--retry-all-errors",
            "--retry-delay",
            "2",
            "-o",
            "/dev/null",
            "-w",
            "code=%{http_code}\n",
            &format!("https://{host}/ready"),
        ],
        tag,
    )
    .await;

    // The control: the same route on a cluster with no issuer is refused at plan, by name.
    let mut bare = sandbox.clone();
    bare.set_tls(tls::Tls::default());
    let refused = crate::adapter::KubernetesTarget::new(Arc::new(bare))
        .plan(
            &TargetCx::new(),
            &target,
            &workload,
            &Observed::absent(subject.clone()),
        )
        .await
        .unwrap_err();

    adapter
        .destroy(
            &TargetCx::new(),
            &target,
            &subject,
            IdempotencyKey::derived(&format!("tls:{tag}:destroy")),
        )
        .await
        .unwrap();
    let left = admin
        .get(&format!("/api/v1/namespaces/{ns}/secrets/{secret}"))
        .await
        .unwrap();
    let _ = admin.delete(&format!("/api/v1/namespaces/{ns}")).await;

    assert!(running, "the workload never became ready");
    assert!(
        account.is_some(),
        "the namespaced ACME issuer never became ready"
    );
    assert!(
        certificate.is_some(),
        "the route's certificate was never issued"
    );
    let kept = kept.expect("the certificate's Secret");
    assert_eq!(kept["type"], "kubernetes.io/tls");
    assert_eq!(
        kept["metadata"]["annotations"]["cert-manager.io/alt-names"],
        host.as_str()
    );
    assert!(
        served.contains("code=200"),
        "not served over HTTPS: {served}"
    );
    assert!(
        served.to_lowercase().contains("pebble"),
        "the served certificate is not the test ACME server's: {served}"
    );
    let TargetError::Invalid(why) = refused else {
        panic!("a host without a certificate is refused for good: {refused:?}");
    };
    assert!(
        why.contains("routes/web: no certificate can be had for") && why.contains(&host),
        "{why}"
    );
    assert!(
        left.is_none(),
        "the certificate's Secret outlived its route"
    );
}

/// A cert-manager object whose `Ready` condition is true.
fn ready(object: &Value) -> bool {
    object["status"]["conditions"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|c| c["type"] == "Ready" && c["status"] == "True")
}

/// One value of the sandbox's `sandbox.env`.
fn sandbox_env(key: &str) -> String {
    sandbox()
        .and_then(|env| env.get(key).cloned())
        .unwrap_or_default()
}

/// A workload of one process `web` of the sandbox's conformance image, with `replicas`.
fn web_workload(
    sandbox: &crate::testing::Sandbox,
    replicas: u32,
) -> ever_one_deploy_api::workload::Workload {
    let (image, _) = sandbox.images();
    serde_json::from_value(json!({
        "processes": [{ "name": "web", "image": image, "replicas": replicas,
                        "ports": [{ "name": "http", "port": 8080 }],
                        "probes": { "readiness": { "kind": "http", "port": "http", "path": "/ready" } } }],
    }))
    .unwrap()
}

/// A-H07-12, the policy half, on a real cluster: a managed namespace's default-deny
/// `NetworkPolicy` refuses a call from another namespace and lets a call from the same
/// namespace through (the control).
#[tokio::test]
async fn another_namespace_is_denied_the_same_namespace_is_allowed() {
    use std::sync::Arc;

    use ever_one_core::WorkspaceId;
    use ever_one_deploy_api::workload_target::{IdempotencyKey, Subject, TargetCx, WorkloadTarget};
    use ever_one_k8s_render::names;

    let Some(sandbox) = crate::testing::Sandbox::from_env().await else {
        eprintln!("skipped: KUBE_SANDBOX_ENV names no kube-sandbox");
        return;
    };
    let tag = tag();
    let subject = Subject::new(
        WorkspaceId::new(),
        format!("prj_np{tag}"),
        format!("env_np{tag}"),
        format!("res_np{tag}"),
    );
    let adapter = crate::adapter::KubernetesTarget::new(Arc::new(sandbox.clone()));
    let target = sandbox.target("tgt_sandbox_np");
    let running = converge(
        &adapter,
        &target,
        &subject,
        &web_workload(&sandbox, 1),
        &format!("np:{tag}:apply"),
    )
    .await;
    let ns = names::namespace_name(&subject.project, &subject.environment, None, None);
    let service = names::child_name(&names::resource_name(&subject.resource), "web");
    let url = format!("http://{service}.{ns}.svc.cluster.local:8080/ready");
    let image = sandbox_env("KUBE_SANDBOX_CURL_IMAGE");
    let admin = sandbox.admin();
    // From the same namespace (a pod of its own, admitted by the policy's same-namespace rule).
    let inside = curl_in(
        admin,
        &image,
        &ns,
        false,
        &[
            "-fsS",
            "--retry",
            "20",
            "--retry-all-errors",
            "--retry-delay",
            "2",
            "-o",
            "/dev/null",
            "-w",
            "code=%{http_code}\n",
            &url,
        ],
        &tag,
    )
    .await;
    // From a namespace without Ever One's policy: only the target's own ingress rule decides.
    let other = format!("ever-one-np-check-{tag}");
    let outside = curl_in(
        admin,
        &image,
        &other,
        true,
        &[
            "-sS",
            "--max-time",
            "5",
            "-o",
            "/dev/null",
            "-w",
            "code=%{http_code}\n",
            &url,
        ],
        &tag,
    )
    .await;
    adapter
        .destroy(
            &TargetCx::new(),
            &target,
            &subject,
            IdempotencyKey::derived(&format!("np:{tag}:destroy")),
        )
        .await
        .unwrap();
    let _ = admin.delete(&format!("/api/v1/namespaces/{ns}")).await;
    assert!(running, "the workload never became ready");
    assert!(
        inside.contains("code=200"),
        "the same namespace is refused: {inside}"
    );
    // Dropped by the policy: the connection times out (curl's exit 28), it is not refused.
    assert!(
        !outside.contains("code=200") && outside.contains("(28)"),
        "another namespace got through the default-deny policy, or failed for another reason: {outside}"
    );
}

/// A-H07-12, the drain half, on a real cluster: with two replicas the process's
/// `PodDisruptionBudget` lets a drain take one pod and refuses the second until the first is
/// replaced and ready, so one ready pod always serves; once the replacement is ready the second
/// goes too (the control).
#[tokio::test]
async fn a_drain_keeps_one_ready_pod() {
    use std::sync::Arc;

    use ever_one_core::WorkspaceId;
    use ever_one_deploy_api::workload_target::{IdempotencyKey, Subject, TargetCx, WorkloadTarget};
    use ever_one_k8s_render::names;

    let Some(sandbox) = crate::testing::Sandbox::from_env().await else {
        eprintln!("skipped: KUBE_SANDBOX_ENV names no kube-sandbox");
        return;
    };
    let tag = tag();
    let subject = Subject::new(
        WorkspaceId::new(),
        format!("prj_dr{tag}"),
        format!("env_dr{tag}"),
        format!("res_dr{tag}"),
    );
    let adapter = crate::adapter::KubernetesTarget::new(Arc::new(sandbox.clone()));
    let target = sandbox.target("tgt_sandbox_drain");
    let workload = web_workload(&sandbox, 2);
    let running = converge(
        &adapter,
        &target,
        &subject,
        &workload,
        &format!("dr:{tag}:apply"),
    )
    .await;
    let ns = names::namespace_name(&subject.project, &subject.environment, None, None);
    let admin = sandbox.admin();
    let selector = format!(
        "labelSelector={}",
        ever_one_k8s_apply::encode_query(&format!(
            "{}={}",
            names::label::RESOURCE,
            names::label_value(&subject.resource)
        ))
    );
    let pods = admin
        .list(&format!("/api/v1/namespaces/{ns}/pods"), &selector, 10)
        .await
        .unwrap()
        .items;
    let names_of: Vec<String> = pods
        .iter()
        .filter_map(|p| p["metadata"]["name"].as_str().map(str::to_owned))
        .collect();
    let evict = |pod: String| {
        let ns = ns.clone();
        async move {
            let body = json!({ "apiVersion": "policy/v1", "kind": "Eviction",
                               "metadata": { "name": pod, "namespace": ns } });
            admin
                .call(
                    Method::POST,
                    &format!("/api/v1/namespaces/{ns}/pods/{pod}/eviction"),
                    Body::Json(&body),
                )
                .await
                .map_or(0, |a| a.status.as_u16())
        }
    };
    let first = evict(names_of[0].clone()).await;
    let second = evict(names_of[1].clone()).await;
    // Whatever happens next, the process still serves: one ready replica at least.
    let cx = TargetCx::new();
    let during = adapter.observe(&cx, &target, &subject).await.unwrap();
    let mut later = 0;
    for _ in 0..120 {
        later = evict(names_of[1].clone()).await;
        if later == 201 {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    adapter
        .destroy(
            &cx,
            &target,
            &subject,
            IdempotencyKey::derived(&format!("dr:{tag}:destroy")),
        )
        .await
        .unwrap();
    let _ = admin.delete(&format!("/api/v1/namespaces/{ns}")).await;
    assert!(running, "the workload never became ready");
    assert_eq!(names_of.len(), 2, "two replicas: {names_of:?}");
    assert_eq!(first, 201, "the budget lets one pod go");
    assert_eq!(
        second, 429,
        "the budget keeps the second until the first is replaced"
    );
    assert!(
        during.processes.iter().all(|p| p.ready_replicas >= 1),
        "a ready replica serves throughout"
    );
    assert_eq!(
        later, 201,
        "once the replacement is ready the second pod may go"
    );
}

/// A-H07-1's `http_call` (H21) on a real cluster: the conformance image's `GET /ready`
/// answers 200 through the API server's service proxy, with the token the RBAC table grants; a
/// path the image does not serve answers its own 404 (the process's answer, not a refusal); a
/// process that does not run and a port that is not open are refused by name.
#[tokio::test]
async fn a_process_answers_at_its_own_address_through_the_api_server() {
    use std::sync::Arc;

    use ever_one_core::WorkspaceId;
    use ever_one_deploy_api::workload_target::{
        HttpRequest, IdempotencyKey, Subject, TargetCx, TargetError, WorkloadTarget,
    };
    use ever_one_k8s_render::names;

    let Some(sandbox) = crate::testing::Sandbox::from_env().await else {
        eprintln!("skipped: KUBE_SANDBOX_ENV names no kube-sandbox");
        return;
    };
    let tag = tag();
    let subject = Subject::new(
        WorkspaceId::new(),
        format!("prj_hc{tag}"),
        format!("env_hc{tag}"),
        format!("res_hc{tag}"),
    );
    let adapter = crate::adapter::KubernetesTarget::new(Arc::new(sandbox.clone()));
    let target = sandbox.target("tgt_sandbox_http");
    let running = converge(
        &adapter,
        &target,
        &subject,
        &web_workload(&sandbox, 1),
        &format!("hc:{tag}:apply"),
    )
    .await;
    let cx = TargetCx::new();
    let get = |path: &str| HttpRequest {
        method: "GET".into(),
        path: path.into(),
        headers: Vec::new(),
        body: Vec::new(),
    };
    // The Service's endpoints follow readiness: a few tries while the endpoint slice catches up.
    let mut ready = None;
    for _ in 0..60 {
        let answer = adapter
            .http_call(&cx, &target, &subject, "web", "http", get("/ready"))
            .await;
        let done = matches!(&answer, Ok(a) if a.status == 200);
        ready = Some(answer);
        if done {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let missing = adapter
        .http_call(&cx, &target, &subject, "web", "http", get("/no-such-page"))
        .await;
    let gone = adapter
        .http_call(&cx, &target, &subject, "worker", "http", get("/ready"))
        .await;
    let closed = adapter
        .http_call(&cx, &target, &subject, "web", "admin", get("/ready"))
        .await;
    adapter
        .destroy(
            &cx,
            &target,
            &subject,
            IdempotencyKey::derived(&format!("hc:{tag}:destroy")),
        )
        .await
        .unwrap();
    let ns = names::namespace_name(&subject.project, &subject.environment, None, None);
    let _ = sandbox
        .admin()
        .delete(&format!("/api/v1/namespaces/{ns}"))
        .await;
    assert!(running, "the workload never became ready");
    let ready = ready.unwrap().unwrap();
    assert_eq!(
        ready.status,
        200,
        "{}",
        String::from_utf8_lossy(&ready.body)
    );
    let missing = missing.unwrap();
    assert_eq!(
        missing.status,
        404,
        "{}",
        String::from_utf8_lossy(&missing.body)
    );
    assert!(matches!(gone, Err(TargetError::Invalid(_))), "{gone:?}");
    assert!(matches!(closed, Err(TargetError::Invalid(_))), "{closed:?}");
}

/// A-H07-12's quota half (decision 12) on a real cluster: with the quota on, the namespace
/// gets its `ResourceQuota` before the workload, and the workload still becomes ready under it
/// (the quota counts the pod a rolling update adds); after the destroy the quota allows no pod.
#[tokio::test]
async fn the_namespace_quota_admits_what_ever_one_runs() {
    use std::sync::Arc;

    use ever_one_core::WorkspaceId;
    use ever_one_deploy_api::workload_target::{IdempotencyKey, Subject, TargetCx, WorkloadTarget};
    use ever_one_k8s_render::names;

    let Some(mut sandbox) = crate::testing::Sandbox::from_env().await else {
        eprintln!("skipped: KUBE_SANDBOX_ENV names no kube-sandbox");
        return;
    };
    sandbox.set_quota(true);
    let tag = tag();
    let subject = Subject::new(
        WorkspaceId::new(),
        format!("prj_qt{tag}"),
        format!("env_qt{tag}"),
        format!("res_qt{tag}"),
    );
    let adapter = crate::adapter::KubernetesTarget::new(Arc::new(sandbox.clone()));
    let target = sandbox.target("tgt_sandbox_quota");
    let mut workload = web_workload(&sandbox, 2);
    workload.processes[0].resources.cpu_millis = 100;
    workload.processes[0].resources.memory_mib = 64;
    let running = converge(
        &adapter,
        &target,
        &subject,
        &workload,
        &format!("qt:{tag}:apply"),
    )
    .await;
    let ns = names::namespace_name(&subject.project, &subject.environment, None, None);
    let admin = sandbox.admin();
    let quota_path = format!("/api/v1/namespaces/{ns}/resourcequotas/ever-one-default");
    let during = admin.get(&quota_path).await.unwrap();
    adapter
        .destroy(
            &TargetCx::new(),
            &target,
            &subject,
            IdempotencyKey::derived(&format!("qt:{tag}:destroy")),
        )
        .await
        .unwrap();
    let after = admin.get(&quota_path).await.unwrap();
    let _ = admin.delete(&format!("/api/v1/namespaces/{ns}")).await;
    assert!(running, "the workload never became ready under its quota");
    let during = during.expect("the namespace has its quota");
    // Two replicas plus one: 100m x 3 with a fifth more; pods 3 with a fifth more.
    assert_eq!(during["spec"]["hard"]["limits.cpu"], "360m", "{during}");
    assert_eq!(during["spec"]["hard"]["pods"], "4", "{during}");
    assert_eq!(after.expect("the quota stays")["spec"]["hard"]["pods"], "0");
}

/// A-H07-15 on a real cluster: a field Ever One wrote and another manager changed is applied
/// again by the checkup; a count an autoscaler owns is left alone over ten checkups, while the
/// same field without an autoscaler is restored (the control); an object marked
/// `one.ever.co/paused` is left as it is.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario on a real cluster: two resources, drift, ten checkups, a pause"
)]
async fn drift_is_restored_but_an_autoscaled_count_is_not_fought() {
    use std::sync::Arc;

    use ever_one_core::WorkspaceId;
    use ever_one_deploy_api::workload::Workload;
    use ever_one_deploy_api::workload_target::{IdempotencyKey, Subject, TargetCx, WorkloadTarget};
    use ever_one_k8s_render::names;

    let Some(sandbox) = crate::testing::Sandbox::from_env().await else {
        eprintln!("skipped: KUBE_SANDBOX_ENV names no kube-sandbox");
        return;
    };
    let tag = tag();
    let workspace = WorkspaceId::new();
    let subject = |name: &str| {
        Subject::new(
            workspace,
            format!("prj_df{tag}"),
            format!("env_df{tag}"),
            format!("res_df{name}{tag}"),
        )
    };
    let (fixed, scaled) = (subject("a"), subject("b"));
    let (image, _) = sandbox.images();
    let workload = |autoscale: Value| -> Workload {
        let mut process = json!({ "name": "web", "image": image, "replicas": 1,
                                  "ports": [{ "name": "http", "port": 8080 }],
                                  "probes": { "readiness": { "kind": "http", "port": "http", "path": "/ready" } } });
        if !autoscale.is_null() {
            process["autoscale"] = autoscale;
        }
        serde_json::from_value(json!({ "processes": [process] })).unwrap()
    };
    let adapter = crate::adapter::KubernetesTarget::new(Arc::new(sandbox.clone()));
    let target = sandbox.target("tgt_sandbox_drift");
    let running = converge(
        &adapter,
        &target,
        &fixed,
        &workload(Value::Null),
        &format!("df:{tag}:a"),
    )
    .await
        && converge(
            &adapter,
            &target,
            &scaled,
            &workload(json!({ "min": 1, "max": 3 })),
            &format!("df:{tag}:b"),
        )
        .await;

    let admin = sandbox.admin();
    let ns = names::namespace_name(&fixed.project, &fixed.environment, None, None);
    let deployment = |s: &Subject| {
        format!(
            "/apis/apps/v1/namespaces/{ns}/deployments/{}",
            names::child_name(&names::resource_name(&s.resource), "web")
        )
    };
    let patch = |path: String, body: Value| async move {
        admin
            .call(Method::PATCH, &path, Body::MergePatch(&body))
            .await
            .map_or(0, |a| a.status.as_u16())
    };
    // Another manager changes what Ever One wrote: a count, and an annotation of its own.
    let drifted = patch(
        deployment(&fixed),
        json!({ "spec": { "replicas": 2 },
                "metadata": { "annotations": { "one.ever.co/spec-hash": "changed-by-hand" } } }),
    )
    .await;
    let autoscaled = patch(deployment(&scaled), json!({ "spec": { "replicas": 2 } })).await;
    let mut checkups = Vec::new();
    for _ in 0..10 {
        checkups.push(adapter.checkup(&target).await.unwrap());
    }
    let fixed_after = admin.get(&deployment(&fixed)).await.unwrap().unwrap();
    let scaled_after = admin.get(&deployment(&scaled)).await.unwrap().unwrap();

    // A person pauses the object: the checkup leaves it as it is.
    let paused = patch(
        deployment(&fixed),
        json!({ "spec": { "replicas": 3 },
                "metadata": { "annotations": { crate::adapter::PAUSED: "true" } } }),
    )
    .await;
    let while_paused = adapter.checkup(&target).await.unwrap();
    let fixed_paused = admin.get(&deployment(&fixed)).await.unwrap().unwrap();

    let cx = TargetCx::new();
    for (s, key) in [(&fixed, "a"), (&scaled, "b")] {
        adapter
            .destroy(
                &cx,
                &target,
                s,
                IdempotencyKey::derived(&format!("df:{tag}:{key}:destroy")),
            )
            .await
            .unwrap();
    }
    let _ = admin.delete(&format!("/api/v1/namespaces/{ns}")).await;

    assert!(running, "the workloads never became ready");
    assert_eq!(
        (drifted, autoscaled, paused),
        (200, 200, 200),
        "the hand-made changes"
    );
    let repaired = |s: &Subject| {
        checkups
            .iter()
            .flat_map(|d| d.restored.iter())
            .filter(|(r, _)| r.resource == s.resource)
            .count()
    };
    assert_eq!(
        repaired(&fixed),
        1,
        "restored once, then nothing to do: {checkups:?}"
    );
    assert_eq!(
        fixed_after["spec"]["replicas"], 1,
        "the count Ever One wrote is back"
    );
    assert_ne!(
        fixed_after["metadata"]["annotations"]["one.ever.co/spec-hash"],
        "changed-by-hand"
    );
    assert_eq!(
        repaired(&scaled),
        0,
        "the autoscaler's count is not fought: {checkups:?}"
    );
    assert_eq!(
        scaled_after["spec"]["replicas"], 2,
        "left to the autoscaler"
    );
    let writes_replicas = scaled_after["metadata"]["managedFields"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["manager"] == "ever-one")
        .any(|m| m["fieldsV1"]["f:spec"].get("f:replicas").is_some());
    assert!(
        !writes_replicas,
        "Ever One does not own an autoscaled count"
    );
    assert_eq!(
        fixed_paused["spec"]["replicas"], 3,
        "a paused object is left alone"
    );
    assert!(
        while_paused
            .paused
            .iter()
            .any(|p| p.starts_with("Deployment/")),
        "{while_paused:?}"
    );
}

/// A-H07-14 on a real cluster: prune deletes what the resource's inventory holds and the new
/// render drops (a removed route's Ingress), and never an object no apply of it wrote: a Service
/// labelled by hand as the resource's survives the apply and the destroy (a prune by label would
/// have deleted it) and is reported as an orphan.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario on a real cluster: apply, a hand-made object, shrink, destroy"
)]
async fn prune_follows_the_inventory_and_orphans_are_reported() {
    use std::sync::Arc;

    use ever_one_core::WorkspaceId;
    use ever_one_deploy_api::workload::Workload;
    use ever_one_deploy_api::workload_target::{IdempotencyKey, Subject, TargetCx, WorkloadTarget};
    use ever_one_k8s_render::names;

    let Some(sandbox) = crate::testing::Sandbox::from_env().await else {
        eprintln!("skipped: KUBE_SANDBOX_ENV names no kube-sandbox");
        return;
    };
    let tag = tag();
    let subject = Subject::new(
        WorkspaceId::new(),
        format!("prj_or{tag}"),
        format!("env_or{tag}"),
        format!("res_or{tag}"),
    );
    let (image, _) = sandbox.images();
    let workload = |route: bool| -> Workload {
        let routes = if route {
            json!([{ "name": "web", "process": "web", "port": "http" }])
        } else {
            json!([])
        };
        serde_json::from_value(json!({
            "processes": [{ "name": "web", "image": image, "replicas": 1,
                            "ports": [{ "name": "http", "port": 8080 }],
                            "probes": { "readiness": { "kind": "http", "port": "http", "path": "/ready" } } }],
            "routes": routes,
        }))
        .unwrap()
    };
    let adapter = crate::adapter::KubernetesTarget::new(Arc::new(sandbox.clone()));
    let target = sandbox.target("tgt_sandbox_orphans");
    let first = converge(
        &adapter,
        &target,
        &subject,
        &workload(true),
        &format!("or:{tag}:1"),
    )
    .await;

    let admin = sandbox.admin();
    let ns = names::namespace_name(&subject.project, &subject.environment, None, None);
    let resource = names::resource_name(&subject.resource);
    let stray = names::child_name(&resource, "by-hand");
    let stray_path = format!("/api/v1/namespaces/{ns}/services/{stray}");
    // A Service made by hand and labelled as the resource's.
    let made = admin
        .apply(
            &stray_path,
            &json!({ "apiVersion": "v1", "kind": "Service",
                     "metadata": { "name": stray, "namespace": ns,
                                   "labels": { names::label::RESOURCE: names::label_value(&subject.resource),
                                               names::label::MANAGED_BY: names::MANAGED_BY } },
                     "spec": { "selector": { "app": "nothing" }, "ports": [{ "port": 80 }] } }),
        )
        .await;
    let reported = adapter.orphans(&target).await.unwrap();

    // The route goes: its Ingress was in the inventory, the hand-made Service never was.
    let second = converge(
        &adapter,
        &target,
        &subject,
        &workload(false),
        &format!("or:{tag}:2"),
    )
    .await;
    let ingress_path = format!(
        "/apis/networking.k8s.io/v1/namespaces/{ns}/ingresses/{}",
        names::child_name(&resource, "route-web")
    );
    let ingress_after = admin.get(&ingress_path).await.unwrap();
    let stray_after_apply = admin.get(&stray_path).await.unwrap();
    adapter
        .destroy(
            &TargetCx::new(),
            &target,
            &subject,
            IdempotencyKey::derived(&format!("or:{tag}:destroy")),
        )
        .await
        .unwrap();
    let deployment_after = admin
        .get(&format!(
            "/apis/apps/v1/namespaces/{ns}/deployments/{}",
            names::child_name(&resource, "web")
        ))
        .await
        .unwrap();
    let stray_after_destroy = admin.get(&stray_path).await.unwrap();
    let still = adapter.orphans(&target).await.unwrap();
    let _ = admin.delete(&format!("/api/v1/namespaces/{ns}")).await;

    assert!(first && second, "the workload never became ready");
    assert!(made.is_ok(), "{made:?}");
    let here = |orphans: &[crate::adapter::Orphan]| -> Vec<String> {
        orphans
            .iter()
            .filter(|o| o.namespace == ns)
            .map(|o| format!("{}/{}", o.kind, o.name))
            .collect()
    };
    assert_eq!(
        here(&reported),
        [format!("Service/{stray}")],
        "only the hand-made object"
    );
    assert!(
        ingress_after.is_none(),
        "the dropped route's Ingress is pruned"
    );
    assert!(
        stray_after_apply.is_some(),
        "an object no apply wrote is never pruned"
    );
    assert!(
        deployment_after.is_none(),
        "the destroy removes the inventory"
    );
    assert!(stray_after_destroy.is_some(), "nor destroyed");
    assert_eq!(
        here(&still),
        [format!("Service/{stray}")],
        "and still reported"
    );
}

/// Decision 14 on a real cluster: a process's secret value reaches its pod from a Secret of its
/// release, applied with the Deployment, which references it and never holds the value; a Secret
/// whose pieces are all pinned is immutable; a changed reference makes a new Secret; prune keeps
/// the last three applies' Secrets for a rollback and removes the older one.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario on a real cluster: four applies, then what stays"
)]
async fn secret_values_reach_the_pod_from_a_release_secret() {
    use std::sync::Arc;

    use async_trait::async_trait;
    use ever_one_core::{OneError, WorkspaceId};
    use ever_one_deploy_api::workload::{EnvVar, SecretAddress, SecretPiece, SecretRef, Workload};
    use ever_one_deploy_api::workload_target::{IdempotencyKey, Subject, TargetCx, WorkloadTarget};
    use ever_one_k8s_render::{names, standard};
    use ever_one_secrets_api::SecretValue;
    use ever_one_secrets_api::config::{
        ConfigResolver, ResolveConfig, ResolveRequest, ResolvedConfig,
    };

    /// Each value is `planted-<the version it is pinned to>`.
    struct Planted;

    #[async_trait]
    impl ResolveConfig for Planted {
        async fn resolve(&self, _: &ResolveRequest) -> Result<ResolvedConfig, OneError> {
            Ok(ResolvedConfig::default())
        }

        async fn materialize(
            &self,
            _: WorkspaceId,
            pieces: &[SecretPiece],
        ) -> Result<SecretValue, OneError> {
            match pieces {
                [SecretPiece::Secret(a)] => Ok(SecretValue::new(format!(
                    "planted-{}",
                    a.version.clone().unwrap_or_default()
                ))),
                _ => Err(OneError::invalid("one piece")),
            }
        }
    }

    let Some(sandbox) = crate::testing::Sandbox::from_env().await else {
        eprintln!("skipped: KUBE_SANDBOX_ENV names no kube-sandbox");
        return;
    };
    let tag = &tag();
    let (image, _) = sandbox.images();
    let workload = |version: &str| {
        let mut w: Workload = serde_json::from_value(json!({
            "processes": [{ "name": "web", "image": image, "replicas": 1,
                            "ports": [{ "name": "http", "port": 8080 }],
                            "probes": { "readiness": { "kind": "http", "port": "http", "path": "/ready" } } }],
        }))
        .unwrap();
        w.processes[0].env.push(EnvVar {
            name: "TOKEN".to_owned(),
            value: None,
            secret_ref: Some(SecretRef {
                name: "TOKEN".to_owned(),
                pinned: vec![SecretPiece::Secret(SecretAddress {
                    backend: "ever".to_owned(),
                    address: "ws/var_1/_/TOKEN".to_owned(),
                    version: Some(version.to_owned()),
                })],
            }),
            resource_ref: None,
        });
        w
    };
    let subject = Subject::new(
        WorkspaceId::new(),
        format!("prj_sec{tag}"),
        format!("env_sec{tag}"),
        format!("res_sec{tag}"),
    );
    let config = ConfigResolver::new();
    config.install(Arc::new(Planted)).unwrap();
    let adapter =
        crate::adapter::KubernetesTarget::new(Arc::new(sandbox.clone())).with_config(config);
    let target = sandbox.target("tgt_sandbox_secrets");
    let ns = names::namespace_name(&subject.project, &subject.environment, None, None);
    let cx = standard::Context::new(ns.clone(), crate::adapter::owner(&subject));
    let name_of = |w: &Workload| standard::env_secrets(w, &cx).unwrap()[0].name.clone();

    let first = workload("1");
    let running = converge(&adapter, &target, &subject, &first, &format!("sec:{tag}:1")).await;
    let admin = sandbox.admin();
    let secret_path = |name: &str| format!("/api/v1/namespaces/{ns}/secrets/{name}");
    let held = admin.get(&secret_path(&name_of(&first))).await.unwrap();
    let deployment = admin
        .get(&format!(
            "/apis/apps/v1/namespaces/{ns}/deployments/{}",
            standard::process_object_name(&cx, "web")
        ))
        .await
        .unwrap();

    // Three more applies, each pinned to another version.
    let tcx = TargetCx::new();
    for version in ["2", "3", "4"] {
        let w = workload(version);
        let observed = adapter.observe(&tcx, &target, &subject).await.unwrap();
        let plan = adapter.plan(&tcx, &target, &w, &observed).await.unwrap();
        adapter
            .apply(
                &tcx,
                &target,
                &plan,
                IdempotencyKey::derived(&format!("sec:{tag}:{version}")),
            )
            .await
            .unwrap();
    }
    let mut left = Vec::new();
    for version in ["1", "2", "3", "4"] {
        left.push(
            admin
                .get(&secret_path(&name_of(&workload(version))))
                .await
                .unwrap()
                .is_some(),
        );
    }
    let _ = adapter
        .destroy(
            &tcx,
            &target,
            &subject,
            IdempotencyKey::derived(&format!("sec:{tag}:destroy")),
        )
        .await;
    let _ = admin.delete(&format!("/api/v1/namespaces/{ns}")).await;

    assert!(running, "the workload never became ready");
    let held = held.expect("the release's Secret");
    assert_eq!(held["immutable"], true, "every piece pinned: immutable");
    let token = base64::engine::general_purpose::STANDARD
        .decode(held["data"]["TOKEN"].as_str().unwrap())
        .unwrap();
    assert_eq!(token, b"planted-1");
    let env =
        deployment.expect("the Deployment")["spec"]["template"]["spec"]["containers"][0]["env"]
            .clone();
    let token_env = env
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "TOKEN")
        .cloned()
        .unwrap();
    assert_eq!(
        token_env["valueFrom"]["secretKeyRef"]["name"],
        name_of(&first).as_str(),
        "{token_env}"
    );
    assert!(
        token_env.get("value").is_none(),
        "never the value: {token_env}"
    );
    assert_eq!(
        left,
        [false, true, true, true],
        "the last three applies' Secrets stay"
    );
}

/// Spec 035 / H14 decision 11 on a real cluster with the `cloudnative-pg` operator:
/// a workload's operator objects are applied in place of its processes, its Secret filled from
/// its reference just in time (never rendered with a value), and the resource is observed
/// through the operator: converged once the `Cluster` reports its instance ready. Destroy removes
/// the objects. Skipped unless the sandbox runs the `cnpg` add-on.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario on a real cluster: apply, converge, read back, destroy"
)]
async fn an_operator_workload_is_applied_and_observed_through_its_operator() {
    use std::sync::Arc;

    use async_trait::async_trait;
    use ever_one_core::{OneError, WorkspaceId};
    use ever_one_deploy_api::workload::{SecretPiece, Workload};
    use ever_one_deploy_api::workload_target::{IdempotencyKey, Subject, TargetCx, WorkloadTarget};
    use ever_one_k8s_render::names;
    use ever_one_secrets_api::SecretValue;
    use ever_one_secrets_api::config::{
        ConfigResolver, ResolveConfig, ResolveRequest, ResolvedConfig,
    };

    struct Planted;

    #[async_trait]
    impl ResolveConfig for Planted {
        async fn resolve(&self, _: &ResolveRequest) -> Result<ResolvedConfig, OneError> {
            Ok(ResolvedConfig::default())
        }

        async fn materialize(
            &self,
            _: WorkspaceId,
            _: &[SecretPiece],
        ) -> Result<SecretValue, OneError> {
            Ok(SecretValue::new("PlantedOwnerPassword0123456789abcdefghij"))
        }
    }

    let Some(sandbox) = crate::testing::Sandbox::from_env().await else {
        eprintln!("skipped: KUBE_SANDBOX_ENV names no kube-sandbox");
        return;
    };
    let target = sandbox.target("tgt_sandbox_operator");
    if !target
        .capabilities
        .operators
        .iter()
        .any(|o| o == "cloudnative-pg")
    {
        eprintln!(
            "skipped: the sandbox runs no cloudnative-pg operator (KUBE_SANDBOX_ADDONS=cnpg)"
        );
        return;
    }
    let tag = &tag();
    let reference = json!({ "name": "OWNER_A", "pinned": [{ "secret": {
        "backend": "ever", "address": "ws/db_x/_/OWNER_A" } }] });
    let workload: Workload = serde_json::from_value(json!({
        "processes": [{ "name": "postgres", "replicas": 1, "image": {
            "registry": "docker.io", "repository": "library/postgres",
            "digest": format!("sha256:{}", "0".repeat(64)) } }],
        "cluster_objects": [
            { "apiVersion": "v1", "kind": "Secret",
              "metadata": { "name": "main-app-owner-a",
                            "annotations": { "one.ever.co/secret-refs":
                                serde_json::to_string(&json!({ "password": reference })).unwrap() } },
              "type": "kubernetes.io/basic-auth", "stringData": { "username": "app_owner_a" } },
            { "apiVersion": "postgresql.cnpg.io/v1", "kind": "Cluster",
              "metadata": { "name": "main" },
              "spec": { "instances": 1, "enableSuperuserAccess": false,
                        "imageName": "ghcr.io/cloudnative-pg/postgresql:18-standard-trixie@sha256:1abcfd1cac6d53cda5185706819aab36d66a4ed88e99fc2ae44ab0826aa99f00",
                        "storage": { "size": "1Gi" },
                        "bootstrap": { "initdb": { "database": "app", "owner": "app_owner_a",
                                                   "secret": { "name": "main-app-owner-a" } } } } }
        ],
    }))
    .unwrap();
    let subject = Subject::new(
        WorkspaceId::new(),
        format!("prj_op{tag}"),
        format!("env_op{tag}"),
        format!("res_op{tag}"),
    );
    let config = ConfigResolver::new();
    config.install(Arc::new(Planted)).unwrap();
    let adapter =
        crate::adapter::KubernetesTarget::new(Arc::new(sandbox.clone())).with_config(config);
    let tcx = TargetCx::new();
    let observed = adapter.observe(&tcx, &target, &subject).await.unwrap();
    let plan = adapter
        .plan(&tcx, &target, &workload, &observed)
        .await
        .unwrap();
    adapter
        .apply(
            &tcx,
            &target,
            &plan,
            IdempotencyKey::derived(&format!("op:{tag}:apply")),
        )
        .await
        .unwrap();
    let mut converged = false;
    for _ in 0..90 {
        if let Ok(o) = adapter.observe(&tcx, &target, &subject).await
            && o.converged(&workload)
        {
            converged = true;
            break;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    let admin = sandbox.admin();
    let ns = names::namespace_name(&subject.project, &subject.environment, None, None);
    let secret = admin
        .get(&format!("/api/v1/namespaces/{ns}/secrets/main-app-owner-a"))
        .await
        .unwrap();
    let cluster = admin
        .get(&format!(
            "/apis/postgresql.cnpg.io/v1/namespaces/{ns}/clusters/main"
        ))
        .await
        .unwrap();
    adapter
        .destroy(
            &tcx,
            &target,
            &subject,
            IdempotencyKey::derived(&format!("op:{tag}:destroy")),
        )
        .await
        .unwrap();
    let left = admin
        .get(&format!(
            "/apis/postgresql.cnpg.io/v1/namespaces/{ns}/clusters/main"
        ))
        .await
        .unwrap();
    let _ = admin.delete(&format!("/api/v1/namespaces/{ns}")).await;

    assert!(converged, "the operator never reported the database ready");
    let secret = secret.expect("the filled Secret");
    let password = base64::engine::general_purpose::STANDARD
        .decode(secret["data"]["password"].as_str().unwrap())
        .unwrap();
    assert_eq!(password, b"PlantedOwnerPassword0123456789abcdefghij");
    let cluster = cluster.expect("the operator's Cluster");
    assert_eq!(
        cluster["metadata"]["labels"][names::label::RESOURCE],
        names::label_value(&subject.resource)
    );
    assert!(left.is_none(), "destroy removes the operator's objects");
}

/// Spec 089 / H68 decision 12 on a real cluster: a workload's own policy for its helpers is in
/// its inventory, so the prune deletes it when the last helper goes and the destroy deletes it
/// with the app. The namespace's own policy for such pods stays through both.
#[tokio::test]
async fn a_helpers_policy_goes_with_the_last_helper_and_with_the_app() {
    use std::sync::Arc;

    use ever_one_core::WorkspaceId;
    use ever_one_deploy_api::workload::Workload;
    use ever_one_deploy_api::workload_target::{IdempotencyKey, Subject, TargetCx, WorkloadTarget};
    use ever_one_k8s_render::{names, policy, standard};

    let Some(sandbox) = crate::testing::Sandbox::from_env().await else {
        eprintln!("skipped: KUBE_SANDBOX_ENV names no kube-sandbox");
        return;
    };
    let tag = tag();
    let subject = Subject::new(
        WorkspaceId::new(),
        format!("prj_rp{tag}"),
        format!("env_rp{tag}"),
        format!("res_rp{tag}"),
    );
    let (image, _) = sandbox.images();
    let workload = |helper: bool| -> Workload {
        let mut processes = vec![json!({ "name": "web", "image": image, "replicas": 1,
            "ports": [{ "name": "http", "port": 8080 }],
            "probes": { "readiness": { "kind": "http", "port": "http", "path": "/ready" } } })];
        if helper {
            processes.push(json!({ "name": "search", "image": image, "replicas": 1,
                "reach": "app", "ports": [{ "name": "http", "port": 8080 }],
                "probes": { "readiness": { "kind": "http", "port": "http", "path": "/ready" } } }));
        }
        serde_json::from_value(json!({ "processes": processes })).unwrap()
    };
    let adapter = crate::adapter::KubernetesTarget::new(Arc::new(sandbox.clone()));
    let target = sandbox.target("tgt_sandbox_reach");
    let admin = sandbox.admin();
    let ns = names::namespace_name(&subject.project, &subject.environment, None, None);
    let cx = standard::Context::new(ns.clone(), crate::adapter::owner(&subject));
    let policies = format!("/apis/networking.k8s.io/v1/namespaces/{ns}/networkpolicies");
    let own = format!("{policies}/{}", standard::reach_policy_name(&cx));
    let namespace_own = format!("{policies}/{}", policy::REACH_NETWORK_POLICY);

    let first = converge(
        &adapter,
        &target,
        &subject,
        &workload(true),
        &format!("rp:{tag}:1"),
    )
    .await;
    let with_helper = admin.get(&own).await.unwrap();
    let second = converge(
        &adapter,
        &target,
        &subject,
        &workload(false),
        &format!("rp:{tag}:2"),
    )
    .await;
    let after_helper = admin.get(&own).await.unwrap();
    let kept_after_helper = admin.get(&namespace_own).await.unwrap();
    let third = converge(
        &adapter,
        &target,
        &subject,
        &workload(true),
        &format!("rp:{tag}:3"),
    )
    .await;
    adapter
        .destroy(
            &TargetCx::new(),
            &target,
            &subject,
            IdempotencyKey::derived(&format!("rp:{tag}:destroy")),
        )
        .await
        .unwrap();
    let after_app = admin.get(&own).await.unwrap();
    let kept_after_app = admin.get(&namespace_own).await.unwrap();
    let _ = admin.delete(&format!("/api/v1/namespaces/{ns}")).await;

    assert!(first && second && third, "the workload never became ready");
    let held = with_helper.expect("the helper's own policy");
    assert_eq!(
        held["spec"]["podSelector"]["matchExpressions"][0]["key"],
        names::label::REACH
    );
    assert!(after_helper.is_none(), "pruned with the last helper");
    assert!(after_app.is_none(), "destroyed with the app");
    assert!(
        kept_after_helper.is_some() && kept_after_app.is_some(),
        "the namespace's policy for helpers stays"
    );
}
