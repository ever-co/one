# Plan H07: Kubernetes targets

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data (`p_kubernetes`, migrations owned by the `kubernetes` plugin)

```sql
CREATE TABLE p_kubernetes.clusters (
  target_id TEXT PRIMARY KEY,                 -- tgt_… in p_compute.targets (kind 'kubernetes'), same transaction
  workspace_id TEXT,                          -- NULL = platform scope (staff, operator-approved)
  mode TEXT NOT NULL CHECK (mode IN ('agent','token','in-cluster')),
  api_server TEXT, api_ip INET,               -- token mode: URL and the pinned address
  ca_pem TEXT, credential_sealed TEXT,        -- sealed_columns entry (token or client key + cert)
  agent_server_id TEXT,                       -- p_compute.servers row of kind 'cluster-agent'
  namespace_scope TEXT NOT NULL DEFAULT 'managed' CHECK (namespace_scope IN ('managed','precreated')),
  route_api TEXT, gateway_ref TEXT, ingress_class TEXT, cluster_issuer TEXT,
  tls_mode TEXT NOT NULL DEFAULT 'cert-manager' CHECK (tls_mode IN ('cert-manager','upstream-terminated','custom-only')),
  egress_allow JSONB NOT NULL DEFAULT '[]', node_selector JSONB NOT NULL DEFAULT '{}', tolerations JSONB NOT NULL DEFAULT '[]',
  quota_enabled BOOLEAN NOT NULL DEFAULT true, limit_range_enabled BOOLEAN NOT NULL DEFAULT true,
  builds_enabled BOOLEAN NOT NULL DEFAULT false,  -- H11 builder-kubernetes may use this cluster
  facts JSONB NOT NULL DEFAULT '{}',          -- discovery (version, nodes, classes, operators, probes)
  validation JSONB, validated_at TIMESTAMPTZ, discovered_at TIMESTAMPTZ,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), detached_at TIMESTAMPTZ
);
CREATE TABLE p_kubernetes.gitops_targets (
  target_id TEXT PRIMARY KEY, workspace_id TEXT,
  vcs_provider TEXT NOT NULL, repo TEXT NOT NULL, branch TEXT NOT NULL DEFAULT 'main', path TEXT NOT NULL DEFAULT '',
  layout TEXT NOT NULL CHECK (layout IN ('flat','fleet-v1')),
  controller TEXT NOT NULL CHECK (controller IN ('argocd','flux','none')),
  auto_merge BOOLEAN NOT NULL DEFAULT false, observer_target_id TEXT,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ
);
CREATE TABLE p_kubernetes.namespaces (
  target_id TEXT NOT NULL, name TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT NOT NULL,
  ref_key TEXT NOT NULL DEFAULT '', created_by_one BOOLEAN NOT NULL, security_level TEXT NOT NULL DEFAULT 'restricted',
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (target_id, name)
);
CREATE TABLE p_kubernetes.inventory (
  target_id TEXT NOT NULL, resource_id TEXT NOT NULL, release_id TEXT NOT NULL,
  api_version TEXT NOT NULL, kind TEXT NOT NULL, namespace TEXT NOT NULL DEFAULT '', name TEXT NOT NULL,
  uid TEXT, applied_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (target_id, api_version, kind, namespace, name)
);
CREATE INDEX inventory_resource ON p_kubernetes.inventory (resource_id, release_id);
CREATE TABLE p_kubernetes.proposals (
  id TEXT PRIMARY KEY,                        -- gop_<ulid>
  target_id TEXT NOT NULL, resource_id TEXT NOT NULL, release_id TEXT NOT NULL, program_id TEXT,
  branch TEXT NOT NULL, commit_sha TEXT, number INT, url TEXT,
  state TEXT NOT NULL CHECK (state IN ('open','merged','closed','superseded','no-change')),
  merge_sha TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), ended_at TIMESTAMPTZ
);
CREATE TABLE p_kubernetes.helm_renders (
  release_id TEXT PRIMARY KEY, chart TEXT NOT NULL, version TEXT NOT NULL, chart_digest TEXT NOT NULL,
  artifact_key TEXT NOT NULL, objects INT NOT NULL, task_id TEXT, rendered_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
```

`compute` migration: `p_compute.servers.kind` accepts `cluster-agent`; the H03 node-target backfill, the BYO server
meter and the 10-server limit filter it out (one `WHERE kind <> 'cluster-agent'` each, each with a test).

## 2. Crates and contracts

### 2.1 `crates/k8s-apply` (T2)

`Client { base, auth: Auth::{InCluster, Bearer{token, ca}, ClientCert{cert, key, ca}}, http }`; `apply(path, &Value,
ApplyOpts{dry_run, force})`, `get`, `list(ListOpts{label_selector, limit, continue})`, `watch(…) -> impl Stream`
(bounded channel), `delete(path, Propagation)`, `discover() -> Discovery`, `logs(pod, LogOpts) -> ByteStream`,
`exec(pod, container, argv, tty) -> ExecChannel` (`v5.channel.k8s.io`), `service_proxy(ns, svc, port, Request) ->
Response` (≤ 1 MiB). `kubeconfig::parse_hardened(&str, context) -> Result<Auth, Refusal>` (decision 6 rules, one
`Refusal` variant per shape). `testing::FakeApiServer` (moved from `hosting`'s tests; records requests for A-H07-2).

### 2.2 `crates/k8s-render` (T2)

`fleet_v1::{render, readme, json}` (moved verbatim); `RenderContext { profile: Standard|FleetV1, namespace, labels,
route_api, gateway, ingress_class, tls_mode, issuer, security: Restricted|Baseline, quota, limit_range, egress_allow,
node_selector, tolerations, runtime_class, pull_secrets }`; `render(&Workload, &RenderContext) -> ObjectSet`;
`policy::{namespace, network_policy, resource_quota, limit_range}`; `routes::{gateway, ingress}` (feature matrix per
controller → `Refusal::RouteFeature(name)`); `helm::post_process(objects, &RenderContext) -> Result<ObjectSet,
Vec<Refusal>>`; `layout::{flat, fleet_v1}`; `ObjectSet::apply_phases()` (decision 21 order); extension point
`ExtraObjects` (H13 PVCs, H14 CloudNativePG, H19 CronJobs).

### 2.3 Contract changes

- `deploy::workload_target`: `Capabilities` gains the decision 8 keys; slot `TargetDirectory { create(&mut PgConnection,
  TargetDraft) -> TargetId, issue_agent_enrollment(&mut PgConnection, target_id, AgentRole::Cluster) -> SingleUseToken,
  link(target_id) -> Option<AgentLink> }` filled by `compute`; optional verb `http_call` (H21) implemented here.
- `deploy::workload`: `Process.autoscale: Option<Autoscale { min, max, cpu_target_pct, memory_target_pct }>` (decision 18;
  the same struct H26 decision 39 uses on nodes).
- `node-proto`: `Hello.role: Node|Cluster`; `Command::Kube(KubeCommand)` with `Discover`, `Apply{objects, dry_run,
  field_manager}`, `Get`, `List`, `Delete`, `Watch{selector}`, `Logs`, `Exec`, `Proxy`; results mirror `k8s-apply`.
- `vcs`: `create_branch(token, repo, name, from_sha)`, `commit_files(token, repo, branch, parent_sha, files:
  &[FileChange{path, content: Option<String>}], message) -> sha` (refused with `Conflict` on a moved parent),
  `open_change_request(token, repo, head, base, title, body) -> ChangeRequest{number, url}`, `change_request(token,
  repo, number) -> {state, merge_sha}`, `close_change_request(token, repo, number, comment)`. GitHub: Git Data API
  (blobs, tree, commit, ref) + Pulls; GitLab: Commits API `actions[]` + Merge Requests; `vcs-fake` in memory. The token
  is the GitOps target's repository connection (H08: the installation's app token with contents and pull-request
  write); the commit author is the requester's linked Git identity, else the app with a `Requested-by:` trailer.

## 3. The cluster agent and its RBAC

`ever-one connect --cluster` (agent image, `Deployment ever-one-agent`, `ServiceAccount ever-one-agent`, namespace
`ever-one-system`, `Lease ever-one-agent`). ClusterRole `ever-one-agent`: get/list/watch nodes, namespaces,
storageclasses, ingressclasses, gatewayclasses, runtimeclasses, volumesnapshotclasses, customresourcedefinitions,
clusterissuers; create/patch/delete namespaces (the agent deletes only namespaces labelled `created_by_one`); get/patch
persistentvolumes (H13 reclaim `Retain`); create rolebindings with `bind` on ClusterRole `ever-one-workloads`
(resourceNames). ClusterRole `ever-one-workloads`, bound per managed namespace: all verbs on deployments, statefulsets,
pods (+exec, log, portforward), services (+proxy), configmaps, secrets, serviceaccounts, PVCs, jobs, cronjobs, HPAs,
PDBs, networkpolicies, resourcequotas, limitranges, ingresses, Gateway API routes, gateways (`ever-one-system` only),
cert-manager certificates/issuers, externalsecrets, volumesnapshots, roles/rolebindings, CloudNativePG kinds; read
events and replicasets. Rows other specs need: `pods/ephemeralcontainers` patch (H18 debug sessions), `metrics.k8s.io`
pods/nodes read (H16); `nodes/proxy` get (H16's kubelet summary) only in the opt-in `detailed-metrics` variant, because
it reaches the kubelet API. `scope=namespaces` variant: the workloads ClusterRole only, bound by the user per
pre-created namespace. The YAML is generated from one table in `kubernetes::rbac` (the same table drives validation).

## 4. Programs (H02)

| Program | Group / conflict | Steps |
|---|---|---|
| `kubernetes.attach` | `cluster-lifecycle` / Refuse | `gate` (ByoKubernetes) → `connect` (agent: wait enrolled ≤ 1 h; token: TLS + `/version`) → `validate` → `confirm` (NeedsHuman on warnings) → `discover` → `activate` (target `healthy`, metering on) |
| `kubernetes.discover` | reconcile, 10 min | `discover` → `capabilities` (write H03 row) → `health` (3 misses → `unreachable`, applies paused) |
| `kubernetes.meter` | schedule, 1 min | node minutes + hourly presence (decision 9) |
| apply (adapter, called by H03 `deployments.rollout`) | — | `render` → `dry_run` (plan) → phases of decision 21 (one step each; release-command Job is a child wait) → `wait_ready` (H03) → `prune` → inventory write |
| `gitops.propose` | `resource-lifecycle` / Queue (cancel supersedes) | decision 28 steps; `observe` delegates to the observer adapter |
| `kubernetes.helm_render` | per release | `task` (runner task `helm template`) → `wait` → `post_process` → `store` (artefact, `helm_renders` row) |
| `kubernetes.detach` | `cluster-lifecycle` / Refuse | `meter_stop` → `remove?` (children: destroy per resource after export answers) → `agent_uninstall` → `tombstone` |

## 5. Frontend (`packages/plugins/kubernetes`)

"Add cluster" wizard (mode → agent manifest with a live "waiting for the agent" state, or kubeconfig/token → validation
report with missing verbs and the RBAC YAML → confirm); cluster page (version, nodes, capacity, classes, operators,
enforcement probes, namespaces, orphans, agent version, link mode, detach); GitOps target page (repository, layout,
controller, pull requests); resource tab "Manifests" (render preview, last plan diff). Live on `kubernetes`, `targets`,
`programs`.

## 6. Tests

Unit: kubeconfig refusals, render goldens, route feature matrix, Helm post-processing, quota maths. Integration (real
Postgres): attach, discovery, inventory/prune, metering ids, surface parity on `FakeApiServer`. `kube-sandbox`: the
conformance per profile and mode, PSA dry run, probes, cert-manager + Pebble, HPA, drain, a Helm chart from a local registry.

## 7. Phases

1. `k8s-apply` (hosting, then runner-k8s) and `k8s-render::fleet_v1` move (A-H07-2, 3) — no behaviour change.
2. Plugin skeleton, `TargetDirectory`, token mode attach + validation + discovery (A-H07-5, 6, 7).
3. Standard render, apply mode, inventory/prune/drift, conformance (A-H07-1, 9, 12, 14, 15).
4. Routes and TLS (A-H07-10, 11); autoscaling/PDB (A-H07-12).
5. Cluster agent and `kube.*` (A-H07-8); billing (A-H07-16).
6. GitOps mode + `vcs` operations + fleet target (A-H07-4).
7. Helm stacks (A-H07-13); detach (A-H07-18); console; docs (`docs/platform/kubernetes.md`, `compute.md` targets).
