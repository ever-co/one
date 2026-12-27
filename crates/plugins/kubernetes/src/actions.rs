//! The plugin's actions (spec 028 §5): the assistant's tools, `/v1/actions` (`ever-one
//! kubernetes …`), MCP, and the routes under `/v1/kubernetes`. One implementation each.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::rbac::{self, Scope};
use crate::{Deps, attach, connection, detach, gitops, manage, preview, store};

fn parse<T: DeserializeOwned>(input: Value) -> Result<T, OneError> {
    serde_json::from_value(input).map_err(|e| OneError::invalid(format!("invalid-input: {e}")))
}

macro_rules! action {
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $destructive:literal, $schema:expr, |$deps:ident, $cx:ident, $input:ident| $body:expr) => {
        pub(crate) struct $ty(pub(crate) Option<Deps>);

        #[async_trait]
        impl Action for $ty {
            fn name(&self) -> &'static str {
                $name
            }
            fn description(&self) -> &'static str {
                $desc
            }
            fn input_schema(&self) -> Value {
                $schema
            }
            fn permission(&self) -> &'static str {
                $perm
            }
            fn destructive(&self) -> bool {
                $destructive
            }
            async fn run(&self, $cx: &ActionContext, $input: Value) -> Result<Value, OneError> {
                let $deps = self.0.as_ref().ok_or_else(|| {
                    OneError::NotConfigured("the kubernetes plugin is not started".into())
                })?;
                $body
            }
        }
    };
}

fn cluster_prop() -> Value {
    json!({ "type": "string", "description": "The cluster's target id (tgt_…)", "pattern": "^tgt_[0-9A-HJKMNP-TV-Z]{26}$" })
}

/// The kubeconfig holds a credential: `writeOnly`, so the assistant never takes one (the cluster is
/// attached with it from the console, the API or the CLI).
fn kubeconfig_prop() -> Value {
    json!({ "type": "string", "maxLength": 262_144, "writeOnly": true,
            "description": "A kubeconfig with one static credential (a service-account token, or a client certificate and key) and the cluster's CA embedded. Commands (`exec`), plugins, file references, proxies and `insecure-skip-tls-verify` are refused. Stored sealed, never shown again." })
}

action!(
    Attach,
    "kubernetes.attach",
    "Attach a Kubernetes cluster to the workspace with a kubeconfig (mode `token`): Ever One checks the version and the access it holds, discovers what the cluster offers, and adds it as a `kubernetes` target. Needs the plan's bring-your-own-Kubernetes feature.",
    "kubernetes:manage",
    false,
    json!({ "type": "object", "properties": {
        "name": { "type": "string", "minLength": 1, "maxLength": 63, "pattern": "^[a-z][a-z0-9-]*$" },
        "mode": { "type": "string", "enum": ["token", "agent", "in-cluster"] },
        "kubeconfig": kubeconfig_prop(),
        "context": { "type": "string", "minLength": 1, "maxLength": 253, "description": "The kubeconfig context to read (needed when it holds several)" },
        "namespace_scope": { "type": "string", "enum": ["managed", "precreated"], "description": "`managed` (default): Ever One creates a namespace per project environment. `precreated`: only the namespaces you prepared." },
        "namespaces": { "type": "array", "maxItems": 50, "items": { "type": "string", "maxLength": 63 } }
    }, "required": ["name"], "additionalProperties": false }),
    |deps, cx, input| attach::attach(deps, cx, parse(input)?).await
);

action!(
    Clusters,
    "kubernetes.clusters",
    "List the workspace's attached Kubernetes clusters: mode, state, version, nodes, the last validation and discovery. Never a credential.",
    "kubernetes:read",
    false,
    json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    |deps, cx, _input| {
        let clusters = store::list(&deps.pool, cx.workspace).await?;
        Ok(json!({ "clusters": clusters.iter().map(store::Cluster::view).collect::<Vec<_>>() }))
    }
);

action!(
    Cluster,
    "kubernetes.cluster",
    "Show one attached cluster: its settings, what discovery found (nodes, classes, operators) and the last validation (missing permissions, version). Never a credential.",
    "kubernetes:read",
    false,
    json!({ "type": "object", "properties": { "cluster": cluster_prop() },
            "required": ["cluster"], "additionalProperties": false }),
    |deps, cx, input| Ok(
        store::get(&deps.pool, cx.workspace, required_str(&input, "cluster")?)
            .await?
            .view()
    )
);

action!(
    Validate,
    "kubernetes.validate",
    "Check an attached cluster now: its version, and every permission of the published RBAC its credential holds (each missing one is listed). An attach that waited for this goes on when it passes.",
    "kubernetes:manage",
    false,
    json!({ "type": "object", "properties": { "cluster": cluster_prop() },
            "required": ["cluster"], "additionalProperties": false }),
    |deps, cx, input| {
        let cluster =
            store::get(&deps.pool, cx.workspace, required_str(&input, "cluster")?).await?;
        let report = attach::validate_now(deps, &cluster).await?;
        if report.passes() {
            attach::wake_attach(deps, &cluster.target_id).await?;
        }
        let mut out = serde_json::to_value(&report).map_err(OneError::internal)?;
        out["passes"] = json!(report.passes());
        out["summary"] = json!(report.summary());
        Ok(out)
    }
);

action!(
    Render,
    "kubernetes.render",
    "Preview what a release of a resource becomes on an attached cluster: the namespace and every object, rendered with the cluster's settings as a rollout renders them; nothing is written to the cluster. The release defaults to the one the resource runs now, the cluster to the one it is placed on. A release holds no secret value, so neither does the preview.",
    "kubernetes:read",
    false,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource (`res_…`)." },
        "release": { "type": "string", "description": "A release of it (`rel_…`); default: the one it runs now." },
        "cluster": cluster_prop(),
    }, "required": ["resource"], "additionalProperties": false }),
    |deps, cx, input| preview::render(deps, cx, &input).await
);

action!(
    Orphans,
    "kubernetes.orphans",
    "List the orphans on an attached cluster: objects labelled as a resource's that no apply of that resource wrote (made or labelled by hand, or left by an older build). They are reported, never deleted.",
    "kubernetes:read",
    false,
    json!({ "type": "object", "properties": { "cluster": cluster_prop() },
            "required": ["cluster"], "additionalProperties": false }),
    |deps, cx, input| {
        let cluster =
            store::get(&deps.pool, cx.workspace, required_str(&input, "cluster")?).await?;
        let orphans = connection::orphans(deps, &cluster).await?;
        Ok(json!({ "cluster": cluster.target_id, "orphans": orphans }))
    }
);

action!(
    DetachCluster,
    "kubernetes.detach",
    "Let go of an attached cluster. `leave` (default): Ever One forgets it and every workload it placed there keeps running. `remove`: every resource Ever One runs there is destroyed first; it needs the answer to the export offer (`export: exported` once each resource is exported, or `export: declined`).",
    "kubernetes:manage",
    true,
    json!({ "type": "object", "properties": {
        "cluster": cluster_prop(),
        "mode": { "type": "string", "enum": ["leave", "remove"] },
        "export": { "type": "string", "enum": ["exported", "declined"], "description": "The answer to the export offer; `remove` needs it" }
    }, "required": ["cluster"], "additionalProperties": false }),
    |deps, cx, input| detach::detach(deps, cx, parse(input)?).await
);

fn gitops_prop() -> Value {
    json!({ "type": "string", "description": "The GitOps target's id (tgt_…)", "pattern": "^tgt_[0-9A-HJKMNP-TV-Z]{26}$" })
}

action!(
    GitopsAttach,
    "kubernetes.gitops_attach",
    "Add a GitOps target: a repository a GitOps controller (Argo CD, Flux, or none) applies. Ever One proposes each release as a change request on it through one of the workspace's repository connections. Needs the plan's bring-your-own-Kubernetes feature. Staff with the `compute` scope may add a platform target (`scope: platform`), offered to workspaces like any platform target; a platform `fleet-v1` target takes placements only from `admin:apps` staff, and no `fleet-v1` target merges its own change requests.",
    "kubernetes:manage",
    false,
    json!({ "type": "object", "properties": {
        "name": { "type": "string", "minLength": 1, "maxLength": 63, "pattern": "^[a-z][a-z0-9-]*$" },
        "connection": { "type": "string", "maxLength": 64, "description": "The workspace's repository connection (con_…) that writes the repository" },
        "host": { "type": "string", "maxLength": 32, "description": "The connection's host (`github`, `gitlab`, …)" },
        "repository": { "type": "string", "maxLength": 200, "description": "`owner/name`" },
        "branch": { "type": "string", "maxLength": 200, "description": "The branch the controller applies (default `main`)" },
        "path": { "type": "string", "maxLength": 200, "description": "Where under the repository's root the files go" },
        "layout": { "type": "string", "enum": ["flat", "fleet-v1"] },
        "controller": { "type": "string", "enum": ["argocd", "flux", "none"] },
        "auto_merge": { "type": "boolean" },
        "observer": { "type": "string", "description": "An attached cluster (tgt_…) that shows what the controller applied" },
        "scope": { "type": "string", "enum": ["workspace", "platform"], "description": "`platform`: a platform target (staff with the `compute` scope); the connection stays the caller's workspace's" },
        "external_store": { "type": "string", "maxLength": 63, "description": "The `ClusterSecretStore` its `ExternalSecret`s read a database's passwords through (default `openbao`)" },
        "external_store_mount": { "type": "string", "maxLength": 100, "description": "That store's KV mount, which must be where the installation's `openbao` secrets backend keeps its values (default `kv`)" },
        "api_server_addresses": { "type": "array", "minItems": 1, "maxItems": 16, "items": { "type": "string", "maxLength": 64 }, "description": "The API server's addresses as the cluster's pods reach it (`<ip>:<port>`, the `kubernetes` EndpointSlice in `default`), for the network policy of a database an operator runs, when the target has no observer cluster" }
    }, "required": ["name", "connection", "host", "repository"], "additionalProperties": false }),
    |deps, cx, input| gitops::attach(deps, cx, parse(input)?).await
);

action!(
    GitopsTargets,
    "kubernetes.gitops_targets",
    "List the workspace's GitOps targets (or, for staff with the `compute` scope, the platform's): repository, branch, path, layout, controller and observer.",
    "kubernetes:read",
    false,
    json!({ "type": "object", "properties": {
        "scope": { "type": "string", "enum": ["workspace", "platform"] }
    }, "additionalProperties": false }),
    |deps, cx, input| gitops::list(deps, cx, input.get("scope").and_then(Value::as_str)).await
);

action!(
    GitopsTarget,
    "kubernetes.gitops_target",
    "Show one GitOps target.",
    "kubernetes:read",
    false,
    json!({ "type": "object", "properties": { "target": gitops_prop() },
            "required": ["target"], "additionalProperties": false }),
    |deps, cx, input| gitops::show(deps, cx, required_str(&input, "target")?).await
);

action!(
    GitopsUpdate,
    "kubernetes.gitops_update",
    "Change a GitOps target's controller, whether Ever One merges its own change requests (`auto_merge`), or the cluster that observes it (`\"\"` stops observing). The repository, branch, path and layout stay: attach another target to use others.",
    "kubernetes:manage",
    false,
    json!({ "type": "object", "properties": {
        "target": gitops_prop(),
        "controller": { "type": "string", "enum": ["argocd", "flux", "none"] },
        "auto_merge": { "type": "boolean", "description": "Merge each change request once it is opened (the host's rules still apply)" },
        "observer": { "type": "string", "description": "An attached cluster (tgt_…) that shows what the controller applied; empty to stop" }
    }, "required": ["target"], "additionalProperties": false }),
    |deps, cx, input| gitops::update(deps, cx, parse(input)?).await
);

action!(
    GitopsRemove,
    "kubernetes.gitops_remove",
    "Remove a GitOps target: it leaves the registry and every list. Nothing is written to its repository.",
    "kubernetes:manage",
    true,
    json!({ "type": "object", "properties": { "target": gitops_prop() },
            "required": ["target"], "additionalProperties": false }),
    |deps, cx, input| gitops::remove(deps, cx, required_str(&input, "target")?).await
);

action!(
    Rbac,
    "kubernetes.rbac",
    "The RBAC YAML that gives Ever One exactly the access it validates against: `cluster` (Ever One creates namespaces) or `namespaces` (only namespaces you prepared). With a cluster, its own scope.",
    "kubernetes:read",
    false,
    json!({ "type": "object", "properties": {
        "cluster": cluster_prop(),
        "scope": { "type": "string", "enum": ["cluster", "namespaces"] }
    }, "additionalProperties": false }),
    |deps, cx, input| {
        let scope = match (
            input.get("scope").and_then(Value::as_str),
            input.get("cluster").and_then(Value::as_str),
        ) {
            (Some(scope), _) => Scope::parse(scope).ok_or_else(|| {
                OneError::invalid("invalid-input: scope is cluster or namespaces")
            })?,
            (None, Some(cluster)) => attach::rbac_scope(
                &store::get(&deps.pool, cx.workspace, cluster)
                    .await?
                    .namespace_scope,
            ),
            (None, None) => Scope::Cluster,
        };
        Ok(json!({ "scope": scope.as_str(), "yaml": rbac::yaml(scope) }))
    }
);

action!(
    Update,
    "kubernetes.update",
    "Change an attached cluster: replace its credential with a new kubeconfig for the same API server (checked at once), or its settings (route API, ingress class, cluster issuer, TLS mode, quota and limit range, builds).",
    "kubernetes:manage",
    false,
    json!({ "type": "object", "properties": {
        "cluster": cluster_prop(),
        "kubeconfig": kubeconfig_prop(),
        "context": { "type": "string", "minLength": 1, "maxLength": 253 },
        "route_api": { "type": "string", "enum": ["gateway", "ingress", "none"] },
        "gateway_ref": { "type": "string", "maxLength": 127, "description": "`<namespace>/<name>` of the Gateway routes attach to (Gateway API)" },
        "ingress_class": { "type": "string", "maxLength": 253 },
        "ingress_namespaces": { "type": "array", "maxItems": 20, "items": { "type": "string", "maxLength": 63 }, "description": "The namespaces the route controller runs in: workloads' NetworkPolicy admits traffic from them" },
        "egress_allow": { "type": "array", "maxItems": 50, "items": { "type": "string", "maxLength": 49 }, "description": "Address ranges (CIDRs) workloads may reach besides the internet" },
        "node_selector": { "type": "object", "maxProperties": 20, "additionalProperties": { "type": "string", "maxLength": 63 }, "description": "Node labels workloads run on" },
        "tolerations": { "type": "array", "maxItems": 20, "items": { "type": "object", "properties": {
            "key": { "type": "string" }, "operator": { "type": "string", "enum": ["Equal", "Exists"] },
            "value": { "type": "string" }, "effect": { "type": "string", "enum": ["NoSchedule", "PreferNoSchedule", "NoExecute"] }
        }, "additionalProperties": false }, "description": "Taints workloads tolerate" },
        "cluster_issuer": { "type": "string", "maxLength": 253 },
        "tls_mode": { "type": "string", "enum": ["cert-manager", "upstream-terminated", "custom-only"] },
        "quota_enabled": { "type": "boolean" },
        "limit_range_enabled": { "type": "boolean" },
        "builds_enabled": { "type": "boolean" }
    }, "required": ["cluster"], "additionalProperties": false }),
    |deps, cx, input| manage::update(deps, cx, parse(input)?).await
);

/// Every action of the plugin.
pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    with(Some(deps))
}

/// The actions' descriptions without a running plugin (the `OpenAPI` document of an unstarted
/// build): running one answers "not started".
pub(crate) fn described() -> Vec<Arc<dyn Action>> {
    with(None)
}

fn with(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    let d = || deps.cloned();
    vec![
        Arc::new(Attach(d())),
        Arc::new(Clusters(d())),
        Arc::new(Cluster(d())),
        Arc::new(Validate(d())),
        Arc::new(Orphans(d())),
        Arc::new(Render(d())),
        Arc::new(DetachCluster(d())),
        Arc::new(GitopsAttach(d())),
        Arc::new(GitopsTargets(d())),
        Arc::new(GitopsTarget(d())),
        Arc::new(GitopsUpdate(d())),
        Arc::new(GitopsRemove(d())),
        Arc::new(Rbac(d())),
        Arc::new(Update(d())),
    ]
}
