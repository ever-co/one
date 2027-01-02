# Spec H07: Kubernetes targets — attach clusters, apply or GitOps, one render

**Parents:** [H03](../024-compute-targets/spec.md) (`WorkloadTarget`, kinds `kubernetes`/`gitops`, `compute-conformance`),
[H01](../022-resource-model/spec.md), [H04](../025-node-agent/spec.md) (agent, link, `node-proto`),
[H06](../027-edge-domains-tls/spec.md) (route model), spec 021,
[architecture](../hosting/01-target-architecture.md) §5.2, §13; D-H0 ([H01](../022-resource-model/spec.md) §0:
Kubernetes is in scope); rule R120 of [spec 001](../001-platform/rules.md) (the plan gate for a customer's own
Kubernetes, which this spec calls and gives a surface).

---

## 1. What this adds

| Piece | Where |
|---|---|
| **`k8s-apply`**: one Kubernetes client (server-side apply, get/list/watch/delete, discovery, logs, exec, service proxy), factored out of `hosting` and `runner-k8s` | new T2 crate `crates/k8s-apply` |
| **`k8s-render`**: one pure render, workload → objects, profiles `standard` and `fleet-v1` (spec 021's render moved in unchanged), GitOps layouts | new T2 crate `crates/k8s-render` |
| **Attach** in three connection modes (dial-out cluster agent, token/kubeconfig, in-cluster), validation, discovery | new plugin `kubernetes` (`p_kubernetes`) |
| **Apply mode**: `WorkloadTarget` for kind `kubernetes` | `kubernetes` plugin |
| **GitOps mode**: `WorkloadTarget` for kind `gitops`: render → branch → commit → pull request → observe | `kubernetes` plugin + `vcs` contract additions |
| **Policy objects**: namespace per project-environment, Pod Security Admission, NetworkPolicy, ResourceQuota, LimitRange, HPA, PDB | `k8s-render` |
| **Helm charts as `stack` sources**, rendered by One, applied as plain manifests | `kubernetes` plugin + a runner task |
| **BYO Kubernetes billing**: the gate called; node-time and presence under `k8s:<cluster>` | `kubernetes` → `Metering` |
| **`kube-sandbox`**: kind/k3d per CI job | `tools/kube-sandbox` |

## 2. User scenarios

1. **Attach without opening the cluster to One (P1).** An Enterprise admin picks "Add cluster → agent", runs the one-time
   `kubectl apply -f -` manifest; the agent dials out; the report lists version, nodes, route and storage classes,
   operators and NetworkPolicy enforcement; the target turns `healthy`. *Test:* `kube-sandbox` with no route between
   One and the API server except the agent's link.
2. **Attach with a kubeconfig (P1).** An `exec` credential plugin is refused; a service-account token is accepted and the
   two verbs it lacks are listed with the RBAC YAML that grants them. *Test:* one fixture per refused shape; a clean one.
3. **Production on Kubernetes (P1).** `web` (2 replicas, `shop.acme.com`) deploys to
   `ever-shop-production`: Deployment, Service, HTTPRoute, Certificate, PDB, NetworkPolicy, ResourceQuota, LimitRange;
   a new release rolls with no unavailable pod; rollback re-applies the previous release. *Test:* `compute-conformance`.
4. **Acme Shop through GitOps (P1).** Staff release it for `stage`; One commits the spec 021 files on branch
   `ever-one/stage/acme-shop-<rel8>` of the fleet's GitOps repository and opens a pull request; an operator merges it;
   ArgoCD applies. *Test:* `vcs-fake` holds exactly what `ever-one apps render` writes; a no-change release opens
   nothing.
5. **A Helm chart as a stack (P2).** `oci://registry.example/charts/meili:0.9.1` renders in a runner task, images pinned
   to digests, objects applied into the environment namespace; uninstall removes all of them. *Test:* fixture chart.
6. **Autoscale and drain (P2).** `autoscale {min 2, max 6, cpu_target_pct 70}` scales out under load; a drain keeps
   one ready pod.
7. **Detach (P2).** "Detach, leave workloads" stops billing and removes the agent; every object keeps serving.

## 3. Decisions

### 3.1 One client, one render

1. **`crates/k8s-apply`** (T2) is `hosting`'s client grown: `reqwest` + rustls for REST, `tokio-tungstenite` (in the
   workspace) for the `v5.channel.k8s.io` exec/port-forward protocol. Verbs: `apply` (field manager `ever-one`,
   `force=true`, optional `dryRun=All`), `get`, `list`, `watch` (bookmarks, relist on 410), `delete` (404 = done),
   `discover`, `logs`, `exec`, `service_proxy`. Objects are `serde_json::Value` plus small typed status views; no
   `kube`/`k8s-openapi` (Q-H07-5). `hosting` moves first (its e2e on the stand-in API server is the guard), then
   `runner-k8s`; request shapes stay byte-equal (A-H07-2).
2. **`crates/k8s-render`** (T2) is the only writer of Kubernetes objects: `render(&Workload, &RenderContext) → ObjectSet`
   (pure, deterministic, ordered by apply phase, kind, name) and `layout(&ObjectSet, Layout) → files`. Apply mode, GitOps
   mode, the preview endpoint and export all call it (a lint test finds `"apiVersion"` literals elsewhere, outside
   `hosting::manifests` and tests).
3. **Spec 021's render moves in unchanged, then gains the workload entry.** Step one moves `apps::{render,readme,json}`
   into `k8s-render::fleet_v1`, `apps` re-exporting; step two adds the workload entry beside the v1 entry, which keeps
   its own input type so no v2 field can reach v1 output. The Acme Shop fixture guards both steps (A21-4, A-H07-3).

### 3.2 Attaching clusters

4. **Three connection modes, one target kind** (`p_kubernetes.clusters.mode`): **`agent`** (BYO default; the cluster
   dials out, One never calls the cluster; private clusters and home labs work);
   **`token`** (One calls a public API server with a service-account token or hardened kubeconfig); **`in-cluster`**
   (One runs inside the cluster with its own service account; off unless the plugin config enables it; staff-only,
   platform scope; the self-host-on-Kubernetes case). A cluster may be marked `builds` so H11's `builder-kubernetes`
   runs build pods in `ever-one-builds` through the same connection.
5. **The cluster agent** is the H04 agent (`ever-one connect --cluster`: same signed image, link, node CA, update waves)
   as `Deployment ever-one-agent` in `ever-one-system`, 2 replicas with leader election on `Lease ever-one-agent` (only
   the leader holds the link). Its identity is a `p_compute.servers` row of new kind `cluster-agent` (tokens,
   enrollment, heartbeat, one live agent reused), excluded from BYO server minutes, the 10-server limit and H03's
   node-target backfill. `node-proto` gains `hello.role = cluster` and `kube.discover|apply|get|list|delete|watch|logs|
   exec|proxy` (`exec` opens H18's console rendezvous). The manifest is issued once by `kubernetes.agent_manifest` with
   a single-use enrollment token (1 hour).
6. **Credential hardening (token mode).** A kubeconfig (parsed with `serde_norway`, H05's YAML crate) is refused when it
   has an `exec` or `auth-provider` user, a file reference, `proxy-url`, `insecure-skip-tls-verify`, a non-`https`
   server, or several contexts without one chosen. The server host is resolved once and pinned; private, loopback,
   link-local and CGNAT addresses are refused on the hosted installation (`crates/outbound` rules) unless the plugin
   config sets `allow_private_api_servers` (self-host default true). Credentials are sealed (`sealed_columns`), never
   returned, logged or evented; rotation is `kubernetes.update`.
7. **Validation** (`kubernetes.attach` step `validate`; again on demand and after agent upgrades): version in the window
   (newest four minors, 1.33–1.36, Q-H07-6); the credential holds the published RBAC (`SelfSubjectRulesReview` per
   managed namespace, `SelfSubjectAccessReview` cluster-wide), each missing verb listed with the YAML that grants it
   (`…/rbac?scope=cluster|namespaces`; the agent's rules are in plan §3); Pod Security Admission present; NetworkPolicy
   **enforcement probed** (server pod, client pod, deny policy in `ever-one-system`; a connecting client means
   `network_policy_enforced = false`). Cluster-admin credentials pass with "broader than needed".
8. **Discovery** (every 10 minutes and on reconnect): nodes (ready, arch, allocatable, zone, taints; usage from
   `metrics.k8s.io`, never from a cluster-wide pod list), API groups, GatewayClasses/Gateways, IngressClasses,
   StorageClasses, VolumeSnapshotClasses, RuntimeClasses, ClusterIssuer names, operator CRDs (CloudNativePG,
   cert-manager, External Secrets, Prometheus operator). It fills H03's capabilities and adds keys to its closed set
   (additive change to `Capabilities`): `route_api` (gateway|ingress|none), `route_features[]`, `storage_classes[]`,
   `rwx_classes[]`, `volume_snapshots`, `volume_expansion`, `autoscaling`, `operators[]`, `network_policy_enforced`,
   `load_balancer`, `dual_stack`, `raw_manifests`, `release_commands`, `cni_encryption`.
9. **Billing (rules R120, R123).** Attaching a workspace cluster asks `GatedWork::ByoKubernetes` (plan feature
   `byo_kubernetes`, Enterprise), as does every metering pass. Each healthy minute, nodes under management (Ready, no
   `NoSchedule` control-plane taint, Q-H07-7) go out as `compute.byo_node_minutes` (id `k8s-node:<cluster>:<node
   uid>:<until>`, `server_id` null, cluster `k8s:<target id>`); presence as `compute.cluster_managed` hourly (id
   `cluster:<ws>:k8s:<target id>:<hour>`). Billing's formula `max(round(node-hours × 300 / 730), 1000)` cents is
   unchanged. `in-cluster` and platform-scope clusters are never billed as BYO (spec 013 decision 8).

### 3.3 Namespaces and pod security

10. **One namespace per project-environment**: `ever-<project slug>-<environment>` (parts cut to 24 characters, a 6-hex
    hash when longer than 63; platform-scope clusters append a 4-hex workspace hash), labelled
    `one.ever.co/{managed,workspace,project,environment}` and
    `pod-security.kubernetes.io/{enforce,warn,audit}=restricted`. A placement may name `namespace`; a namespace One did
    not create is used only when named and is never deleted. Preview refs: `ever-<project>-preview-<ref8>` (H12 owns
    lifecycle). Per-tenant instances: `ever-app-<app>-<tenant>` (H20 sets it through the same override).
11. **Pod security = spec 021 decision 12 on every target**: `runAsNonRoot`, uid/gid 10001 unless the image declares a
    numeric non-root user, seccomp `RuntimeDefault`, no privilege escalation, all capabilities dropped,
    `automountServiceAccountToken: false`, `readOnlyRootFilesystem` with an `emptyDir` at `/tmp`, `enableServiceLinks:
    false`, 15 s pre-stop sleep for routed processes, `maxUnavailable: 0`, hostname topology spread (`ScheduleAnyway`)
    for 2+ replicas, probes from the workload. BYO only: `run_as_root` or `writable_root` per process (namespace drops to
    `baseline`, audit `kubernetes.security_relaxed`). Sandboxed runtimes = `runtimeClassName` when H30 asks and exists.
12. **Policy objects per namespace**: default-deny `NetworkPolicy` (ingress from the same namespace and the route
    controller's namespace; egress to kube-dns, the same namespace, `depends_on` namespaces, the internet minus RFC 1918,
    link-local, CGNAT and loopback, plus the cluster's `egress_allow`; selectors for in-cluster traffic, never a guessed
    pod CIDR), and a second one with the same egress and no ingress for the helpers only their app reaches, which the
    default one leaves out (spec 089 §10); `ResourceQuota` (limits × (max replicas + 1) × 1.2, PVC count and storage,
    LoadBalancer/NodePort counts, or the environment's quota from H24); `LimitRange` (default request 100m/128Mi, limit
    1 CPU/1 GiB, max from the target offer). BYO clusters may switch quota and LimitRange off.

### 3.4 The render

13. **Process → controller:** `Deployment`; `StatefulSet` when a process mounts a per-replica volume (H13);
    `strategy: Recreate` when a Deployment mounts a non-RWX volume (no multi-attach in a surge). `Service`
    `<resource>-<process>` per process with ports, plus `<resource>` for the first routed process; internal address
    `<resource>-<process>.<namespace>.svc.cluster.local:<port>` (what H09's references resolve to). `replicas` omitted
    when an HPA owns it. Images by digest, `IfNotPresent`; registry credentials (H11) as one dockerconfigjson Secret
    per namespace and registry.
14. **Configuration.** Non-secret values are inline `env` (a change rolls pods; the "ConfigMap without checksum does not
    restart pods" lesson). Secret values go just in time into one **immutable** Secret per process and release,
    `<resource>-<process>-env-<config hash8>`, via `envFrom`; the last three releases' Secrets stay for rollback. With
    External Secrets running and an OpenBao backend, an `ExternalSecret` is rendered instead (no value passes through
    One). GitOps mode never writes a Secret: ExternalSecret or refusal.
15. **Routes** (H06 `Route` per `route_api`): **Gateway API** (`HTTPRoute`/`GRPCRoute` in the resource namespace,
    `parentRefs` to the cluster's chosen Gateway; One may create `Gateway ever-one-gateway` in `ever-one-system`, one
    HTTPS listener per bound host, a new Gateway past 60 listeners), **Ingress** (one per route; SSE, body limit and
    timeouts as `nginx`/`traefik` annotations), or `none`. Redirects, headers and path prefixes use standard filters;
    basic/platform auth, rate limits and IP allow-lists only where `route_features` has them. A feature the controller
    cannot express is **refused at plan, named**, never dropped.
16. **TLS.** `upstream-terminated` (the fleet: Cloudflare in front, `ssl-redirect: false`) → HTTP routes only. Otherwise
    cert-manager: a `Certificate` per host (Gateway mode, in `ever-one-system`) or the issuer annotation (Ingress mode),
    from the cluster's named ClusterIssuer or a namespaced `Issuer ever-one-acme` (HTTP-01) One creates (no
    cluster-scoped write). Wildcards need the user's DNS-01 ClusterIssuer; One never copies a DNS token into a cluster.
    H06's uploaded certificates become `kubernetes.io/tls` Secrets. No issuer and no certificate → HTTPS refused with
    the fix. **Internal TLS** on clusters is H07's (pools are H26's): a port marked
    `internal_tls` gets a `Certificate` for `<service>.<namespace>.svc[.cluster.local]` from a per-namespace CA
    `Issuer ever-one-internal`; the CA bundle is mounted (H13 file mount) into `depends_on` consumers with
    `SSL_CERT_FILE`, and H09's reference resolves to `https://` (two apps calling each other). Traffic between
    cluster nodes is encrypted by the CNI where discovery reports it (`cni_encryption`, a capability key; H28 enables it
    on clusters it creates); H30 states the policy (which environments require it).
17. **Layer 4** (H06 `l4_routes`): `Service` type `LoadBalancer` when `load_balancer`, else `NodePort`; TLS `passthrough`
    or `none` (terminate needs a terminating `TLSRoute`). `ipFamilyPolicy: PreferDualStack` when `dual_stack`.
18. **Scaling and disruption.** One workload field for every target, `Process.autoscale { min, max ≤ 50,
    cpu_target_pct (70), memory_target_pct }` (H26 decision 39's names; added to the H01 workload contract here)
    → HPA v2 with 300 s scale-down stabilisation (SSE drains); needs `autoscaling`; node targets get it from H26 and
    refuse it until then. Scale to zero is H26's (nodes) and later on Kubernetes. PDB `maxUnavailable: 1`,
    `unhealthyPodEvictionPolicy: AlwaysAllow` for 2+ replicas (or `min ≥ 2`); none for singletons.
19. **Operators are used, never installed** on BYO clusters (H28 installs add-ons on clusters it creates). H14 renders
    CloudNativePG `Cluster`/`Database`/`Pooler` through `k8s-render` extension functions; H07 applies them. Missing
    operators show in discovery with their upstream install command.

### 3.5 Apply mode

20. **Plan = server-side dry run**: render, apply with `dryRun=All`, compare with live objects → H03's per-process
    actions (`update-in-place` when the pod template is unchanged, `replace` when it changes) plus object lines for the
    console ("PVC data: no change; HPA: create").
21. **Apply order** (one batch per phase, idempotent by H02's key): namespace → RBAC, quota, LimitRange, NetworkPolicy →
    pull and env Secrets → PVCs (H13) → release commands → workloads → Services → routes and certificates → HPA, PDB.
    Release commands (H10) run as a Job (H19's one-off mapping: `backoffLimit: 0`, `activeDeadlineSeconds` = timeout,
    TTL 1 day, same pod security); a failure leaves the previous ReplicaSet serving.
22. **Observe and roll out** from watches: `observedGeneration`, `updated`/`availableReplicas`, conditions, restarts,
    last termination; `CrashLoopBackOff` → `degraded`; `ImagePullBackOff` → `Invalid` with the registry message;
    `FailedScheduling` → `Capacity`. `progressDeadlineSeconds` = H03's rollout timeout. Rollback = apply the previous
    release (never `rollout undo`).
22a. **H10's rollout strategy object, executed on Kubernetes** (H10 owns the object and judges the result; H07 maps
    it): `rolling` → Deployment `RollingUpdate` with H10's `max_surge` and `max_unavailable`, `minReadySeconds` =
    `min_ready_seconds`; `recreate` and `singleton` → `strategy: Recreate`; StatefulSets roll with `RollingUpdate`
    (`partition: 0`). A newer release never interrupts a running rollout; it queues behind it (H10 decision 2).
23. **Inventory, prune, drift.** `p_kubernetes.inventory` holds every object applied per resource and release. After a
    successful rollout, objects absent from the new set are deleted, except PVCs (only H13's delete program) and
    namespaces (only when the environment's last resource goes, One created it, and nothing unmanaged is inside).
    Labelled objects outside the inventory are reported as orphans, never deleted. The H02 checkup (5 minutes)
    re-applies fields another manager changed (event `kubernetes.drift`) unless `one.ever.co/paused=true`.
24. **Labels**: `app.kubernetes.io/{managed-by=ever-one,name,instance,component}` and
    `one.ever.co/{workspace,project,environment,resource,process,release}`; user labels never override them.
    Placement constraints → `nodeSelector`/node affinity; per-cluster `node_selector` and `tolerations` dedicate nodes.
25. **Logs, exec, metrics, calls**: pod logs (bounded follow), `pods/exec` under the console channel rules,
    `metrics.k8s.io` pod CPU/memory, and a bounded HTTP call to a Service (≤ 1 MiB, 30 s) that implements the optional
    `http_call` verb H21 adds to `WorkloadTarget`; through `k8s-apply` or the agent's `kube.*`. The cluster agent also
    hosts H16's log follower and metric reader and H18's exec and ephemeral-container sessions (their RBAC rows are in
    plan §3).
26. **Destroy, export, detach.** `destroy` deletes the inventory (PVCs per decision 23). `export` writes the objects as a
    `flat` layout with Secrets replaced by ExternalSecret stubs (constitution III; H37 imports it).
    `kubernetes.detach --leave` (default) stops metering, removes the agent and leaves every workload running;
    `--remove` destroys each placed resource after H01's export offer.

### 3.6 GitOps mode

27. **A `gitops` target** = repository (H08 source), branch (`main`), path, layout (`flat`: `<path>/<namespace>/<kind>-
    <name>.yaml` + `kustomization.yaml`; `fleet-v1`: spec 021's layout), controller (`argocd`: an Application per
    namespace, release commands as `PreSync` hook Jobs; `flux`: a Kustomization per namespace, release commands refused;
    `none`), `auto_merge` (false), optional `observer_target` (a `kubernetes` target with read access).
28. **Program `gitops.propose`** (group `resource-lifecycle`, `Queue`, H10 decision 2): `render` → `diff` against the
    branch (none → done) → `branch` `ever-one/<env>/<resource>-<rel8>` → `commit` (one commit, attributed to the
    requester; only files carrying the render's marker, as `apps render` requires; never a force-push) → `open` (body =
    plan summary, never a value) → `wait_merge` (webhook or 60 s poll) → `observe` → `report`. A newer release queues
    behind an open proposal; when the user cancels the open one (or closes its pull request), it ends `superseded` with
    the comment "superseded by #N" and the next proposal starts. It uses five new `vcs` operations (plan §2.3)
    implemented by `vcs-github`, `vcs-gitlab` and `vcs-fake`.
29. **Observation.** With an observer, the rollout waits until live objects carry `one.ever.co/release = <rel>` and are
    ready. Without one, the deployment ends `unknown` after the merge with condition `Delivered=True (merged <sha>)`;
    One never marks it running on faith.
30. **The fleet's target** is a `gitops` target of platform scope, offered only to `admin:apps` staff: the fleet's
    GitOps repository, `main`, the `fleet-v1` layout, `argocd`, `auto_merge` false forever, spec 021's
    `ghcr.io/ever-co/*` + environment-tag rule. Merging is the live change. Production placements need two approvals
    (H23; the merge is not one of them).
30a. **Promote is refused on `gitops` targets** (H10 decision 19): each environment's image comes from its own branch's
    build, and a release reaches the next environment only by the branch cascade (fleet rule: never one environment's
    image on another environment's domain). The refusal names the cascade as the way forward.

### 3.7 Helm charts as `stack` sources

31. **Render.** A `stack` may name `helm {chart (oci://, https repository + name, or Git path), version, chart_digest,
    values, release_name}`. `helm template` (pinned binary, Apache-2.0, in the runner image) runs as a `tasks` runner
    task with `--namespace`, `--kube-version`, `--api-versions` from discovery and egress only to the chart source;
    never in the API process. The object list (≤ 32 MiB) is the release's artefact; the chart digest is in the release.
    Helm stacks need `raw_manifests` (Kubernetes only).
32. **Post-processing refuses rather than guesses**: namespace and decision 24 labels forced; cluster-scoped objects
    refused (CRDs skipped; `crds: apply` only with cluster-admin in token/in-cluster mode, audited, Q-H07-9); image
    tags resolved to digests; pod specs checked against decision 11; no Helm release Secret (One's release is the
    state; uninstall = delete the inventory).
32a. **Adoption render.** `RenderContext.adopt` (set by H37 when it adopts a running Helm release or manifests) puts
    decision 24's labels on object metadata only, never on pod templates, so adopting changes no pod and restarts
    nothing; the first release One rolls out itself renders normally.
33. **Secrets in values** render as `ever-secret://<name>` placeholders, substituted just in time **only inside Secret
    objects** (GitOps: a placeholder-only Secret becomes an ExternalSecret); a placeholder anywhere else refuses the
    chart naming the object. The artefact never holds a secret value.

### 3.8 App hosting in apply mode

34. **Covered here:** the shared `k8s-apply` crate, apply-mode container apps by server-side apply, the migration Job
    before the new ReplicaSet (21), namespaces per deployment (10), CNPG objects through the render (19; roles incl.
    Ever Ops' four are H14/H20), global vs per-tenant installs (H20).
35. **Where apply lives, and why:** apply lives in a target adapter, not in `apps`, so every kind uses it
    (constitution I, H03); apps on the fleet cluster stay GitOps through the fleet's target (architecture §13: ArgoCD
    heals the cluster back to the repository, and other production workloads share it; apply on the fleet cluster needs
    operator approval, Q-H07-2); fleet namespaces keep `<id>-<env>` (live identifiers are never renamed); the manifest
    is H01's `ever-app.json` v2.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/k8s-apply` | T2 | new: client, auth, kubeconfig hardening, watch, logs, exec channel, service proxy, fake API server |
| `crates/k8s-render` | T2 | new: `fleet_v1` (moved from `apps`), `standard`, policy objects, Helm post-processing, layouts |
| `crates/plugins/kubernetes` | T4 | new: `p_kubernetes`, programs, `WorkloadTarget` × 2, Helm task, metering, `/v1/kubernetes/*`, topic |
| `crates/plugins/{hosting,runner-k8s,apps}` | T4 | use the shared crates; output unchanged |
| `crates/contracts/deploy` | T1 | `Capabilities` keys; `TargetDirectory` slot (target + agent enrollment in the caller's transaction, filled by `compute`) |
| `crates/contracts/node-proto` | T1 | `hello.role = cluster`; `kube.*` commands |
| `crates/contracts/vcs` + `vcs-{github,gitlab,fake}` | T1/T4 | branch, multi-file commit, change requests |
| `crates/plugins/{compute,billing}` | T4 | server kind `cluster-agent` and its exclusions; `k8s:` node minutes with `server_id` null |
| `crates/runner-agent` | T2 | `connect --cluster`: leader election, `kube.*` executor |
| `packages/plugins/kubernetes` | — | Add-cluster wizard, cluster page, GitOps target page, resource "Manifests" tab |
| `tools/kube-sandbox` | — | kind (ingress-nginx) and k3d (Traefik, Gateway API) profiles; cert-manager, CloudNativePG, metrics-server, External Secrets, csi-hostpath + snapshot CRDs, Pebble |

## 5. Surfaces

Actions: `kubernetes.attach`, `validate`, `agent_manifest`, `update`, `detach`, `gitops_create|gitops_update|
gitops_delete`, `render`. REST: `/v1/kubernetes/clusters` (`POST` attach, `GET`, `PATCH`, `DELETE` detach),
`…/{id}/{validate,agent-manifest,rbac,orphans}`, `/v1/kubernetes/gitops[/{id}]`,
`/v1/kubernetes/resources/{id}/manifests?env=` (render preview, secrets as references). CLI: `ever-one kubernetes attach
--name <n> --mode agent|token|in-cluster [--kubeconfig <f> --context <c>]`, `agent-manifest`, `rbac --scope
cluster|namespaces`, `validate`, `detach --leave|--remove`, `gitops create --repo <o/n> --path <p> --layout
flat|fleet-v1 --controller argocd|flux|none`, `render <resource> --env <e> [--out <dir>]`. Permissions:
`kubernetes:read`, `kubernetes:use` (place resources), `kubernetes:manage` (attach, detach, settings; admins). Topic
`kubernetes`: `id, target_id, name, mode, health, version, nodes_ready, link_mode, updated_at`.

## 6. Acceptance criteria

- **A-H07-1** `compute-conformance` passes for `kubernetes` on `kube-sandbox` (both profiles; `agent`, `token`, `in-cluster`).
- **A-H07-2** `hosting` and `runner-k8s` tests pass unchanged on `k8s-apply`; a recorded site-apply request log is byte-equal.
- **A-H07-3** The Acme Shop fixture is byte-identical through `k8s-render::fleet_v1`; a planted v2 field changes no v1 output.
- **A-H07-4** `gitops.propose` on `vcs-fake` commits exactly the rendered files once and opens one pull request; a
  no-change release opens none; a foreign file survives (a deleting writer fails as control); no committed file holds a
  secret value (planted value; a leaking renderer as control).
- **A-H07-5** Each kubeconfig shape of decision 6 is refused with its reason; a clean kubeconfig is accepted.
- **A-H07-6** No credential in any response, log, event or program state (at-rest proof extended; planted token).
- **A-H07-7** Validation lists exactly the missing verbs (an account lacking `pods/exec` and `patch networkpolicies`;
  full RBAC as control); the probe reports a non-enforcing CNI profile as false (enforcing profile as control).
- **A-H07-8** Agent mode deploys, streams logs and opens exec with no route except the link; killing the leader moves the
  link to the standby within 30 s; workloads keep serving.
- **A-H07-9** Every rendered pod passes PSA `restricted` in a server-side dry run with decision 11's fields; `run_as_root`
  is refused on a platform target and accepted with an audit row on BYO.
- **A-H07-10** Both route profiles serve host/path routing, redirects, SSE (first event < 1 s), WebSocket, gRPC, body
  limits; an inexpressible feature is refused by name (the same feature on a capable controller as control).
- **A-H07-11** HTTPS via cert-manager and Pebble; without an issuer HTTPS is refused unless upstream-terminated or custom.
- **A-H07-12** Decision 12 objects present; cross-namespace traffic denied, same-namespace allowed (control); HPA stays
  within `min`/`max` under load; a drain with a PDB keeps one ready pod.
- **A-H07-13** A chart renders in a task (a spawn hook proves the API process never runs `helm`); cluster-scoped objects
  refused; placeholders substituted only in Secrets; the artefact holds no planted value; uninstall leaves nothing.
- **A-H07-14** Prune deletes only after success; a dropped PVC survives while a dropped ConfigMap is deleted (control);
  orphans are reported, not deleted.
- **A-H07-15** Drift on an owned field is restored; an HPA-owned `replicas` is not fought over 10 checkups (the same
  field without an HPA is restored, control).
- **A-H07-16** Attach refused without `byo_kubernetes`; node minutes and presence carry `k8s:<id>` and deduplicate;
  `in-cluster`/platform-scope clusters emit none (a BYO cluster as control); a `cluster-agent` row makes no node target
  or BYO server minutes.
- **A-H07-17** Every action answers on REST, CLI, MCP and the console (surface-parity test).
- **A-H07-18** `detach --leave` keeps every inventoried object running; `--remove` deletes only after the export answer.
- **A-H07-19** An `internal_tls` port serves a certificate for its Service names that a `depends_on` consumer verifies
  with the mounted bundle; a consumer without the bundle fails verification (control).
- **A-H07-20** A second release while a proposal's pull request is open opens no second pull request until the first is
  merged or cancelled; cancelling it closes the pull request "superseded by #N" and the queued one proceeds; promote
  into an environment placed on a `gitops` target is refused naming the branch cascade (a `kubernetes` target as
  control).
- **A-H07-21** An adoption render (`adopt` set) leaves every pod template byte-equal to the live one and restarts no
  pod (watch counts zero new ReplicaSets); the next normal release adds the labels (control).

## 8. Not in this spec

Creating/upgrading clusters, node pools, CNI/CSI, add-on installs, etcd backups (H28); volume semantics, snapshots,
PVC moves (H13); database engines and roles (H14, H29); CronJob semantics (H19); release commands, approvals, rollback
policy (H10, H23); routes, domains and certificates off Kubernetes (H06); node pools and mesh (H26); log retention and
dashboards (H16); terminal UI (H18); isolation policy (H30); VMs (H31); load balancers off Kubernetes (H32); importing
existing manifests and Helm releases (H37); GPU requests (later; `nvidia.com/gpu` limits reserved); scale to zero and
event-driven autoscaling (later); one resource across several clusters (later).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H07-1 | Zero's `deploy-kubernetes` and the cluster agent | One has its own cluster agent (D-H0); agent mode is the BYO default; Zero's target stays independent. |
| Q-H07-2 | Apply mode on the fleet cluster for Ever's apps | Not used: GitOps through a target with the `fleet-v1` layout; apply on the fleet cluster only with operator approval. |
| Q-H07-3 | Auto-merge of GitOps pull requests | Off; never on a `fleet-v1` target; per-target opt-in for workspaces. |
| Q-H07-4 | An Ever-managed Kubernetes cluster for customers | None by default; only staff add a Kubernetes target with platform scope, with operator approval. |
| Q-H07-5 | The Kubernetes client | The existing client grows (request shapes kept, smaller build); `kube` and `k8s-openapi` are not adopted. |
| Q-H07-6 | Supported Kubernetes versions | Newest four minors (1.33–1.36); older refused. |
| Q-H07-7 | Nodes under management | Ready nodes without a `NoSchedule` control-plane taint, sampled per minute. |
| Q-H07-8 | Helm rendering engine | Pinned `helm template` in a runner task; no Rust re-implementation. |
| Q-H07-9 | CRDs in charts | Skipped; `crds: apply` only with cluster-admin (token/in-cluster), audited. |
| Q-H07-10 | Gateway API or Ingress when both exist | Gateway API when a Gateway is named or may be created; else Ingress. |
| Q-H07-11 | Plan for BYO Kubernetes | Enterprise (rule R120). |
| Q-H07-12 | Observing GitOps | Through an observer cluster, never through the controller's API; without one, `unknown` after merge. |
| Q-H07-13 | How Ever's own apps are deployed | One opens the GitOps pull request, so nobody commits by hand; apply is bound by Q-H07-2. |
| Q-H07-14 | Label prefix on cluster objects | `one.ever.co/<key>` for every Kubernetes label and annotation One writes, H19's Jobs and Zero sites included; container-engine labels on nodes stay `ever.<key>` (H05 decision 4). The one exception is what the `hosting` plugin writes for Zero sites on the `zero-runtime` target: those objects carry `ever-one/*` labels (H21 decision 11: selectors are immutable, so relabelling would recreate every site's Deployment); a Zero site placed through `k8s-render` gets `one.ever.co/*`. |

## 10. Constitution check

I (one adapter plugin; two shared T2 libraries; `deploy`, `node-proto`, `vcs` extended; fakes: the fake API server,
`vcs-fake`, `workload-fake`) ✓ · II (no new linked dependency outside MIT/Apache; `helm`, kind, k3d, cert-manager,
CloudNativePG run as programs; Pebble test-only) ✓ · III (plain-manifest export; credentials sealed; no secret in Git or
artefacts; detach leaves workloads) ✓ · IV (health and rollout live; exec on the console channel) ✓ · V (bounded
discovery and watches; no cluster-wide pod reads) ✓ · VI ✓ · VII (sandbox conformance; a control per absence) ✓ · VIII
(optional plugin; nothing new required) ✓ · IX ✓ · X (spec 021 render and fixture untouched) ✓ · XII ✓ · XIII (D-H0;
rule R120's gate and price) ✓.
