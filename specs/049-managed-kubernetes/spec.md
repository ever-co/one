# Spec H28: Managed Kubernetes — clusters built on provisioned machines

**Parents:** [H27](../048-cloud-providers/spec.md) (machines, firewalls, networks, spread groups, load balancers),
[H04](../025-node-agent/spec.md) (agent, binary packaging, command channel), H07 (attached `kubernetes` targets, the
in-cluster agent, namespaces, Gateway API/cert-manager rendering, Helm as a source), [H02](../023-durable-programs/spec.md),
[target architecture](../hosting/01-target-architecture.md) §5.2 and §13 (a dedicated customer Kubernetes cluster only
with staff approval).

---

## 1. What this adds

H07 deploys into clusters that exist. H28 **creates** them: on machines from a connected cloud account (H27) or on a
workspace's own blank servers, installs and upgrades Kubernetes, runs its add-ons, hands out short-lived credentials, and
deletes it with an export. The finished cluster attaches as an H07 `kubernetes` target.

| Piece | Where |
|---|---|
| **Clusters, node pools, nodes, add-ons, etcd snapshots** | new plugin `managed-k8s` (schema `p_managed_k8s`) |
| **The `k8s-distribution` contract** with providers `k8s-kubeadm` (default), `k8s-k3s`, `k8s-dist-fake` | `crates/contracts/k8s-distribution` (T1); `crates/plugins/k8s-{kubeadm,k3s,dist-fake}` |
| **Host steps on cluster machines**: prepare, init, join, upgrade, reset, etcd snapshot, certificate renewal | agent commands `k8s.*` (`node-proto`, additive, advertised in `hello`), run as transient systemd units |
| **A node-local API proxy** on every machine | `ever-one apiproxy` (same binary, its own systemd unit) |
| **Add-on catalogue**: Cilium, CoreDNS, CSI, cloud controller manager, metrics-server, Gateway API, cert-manager, CloudNativePG, and more, pinned per Kubernetes minor | `crates/plugins/managed-k8s/addons/`, applied with the shared `k8s-apply` crate (spec 021 draft, H07) |
| **Short-lived access**: One as the cluster's token issuer, a `kubectl` exec plugin, break-glass certificates | `managed-k8s` issuer endpoints; CLI `ever-one k8s kubeconfig`, `token`, `proxy` |
| **Lifecycle programs**: create, scale, upgrade one minor at a time, patch, back up etcd, restore, delete with export | `managed-k8s` programs (H02) |

## 2. User scenarios

1. **Create an HA cluster (P1).** A workspace with a connected Hetzner account creates `prod-k8s`: 3 control-plane
   nodes (`cpx21`) and a worker pool of 3 (`cpx41`), Kubernetes newest supported minor. One provisions the machines in a
   spread group, installs Kubernetes, Cilium, the Hetzner CSI and CCM, Gateway API, cert-manager and metrics-server,
   runs smoke checks and attaches the cluster as a target; total under 15 minutes. *Test:* `cluster-sandbox` (fake
   cloud + real VMs) in nightly CI; live tier on Hetzner.
2. **Use it with `kubectl` (P1).** `ever-one k8s kubeconfig prod-k8s` writes a kubeconfig whose credential is fetched
   by `ever-one k8s token`, valid 15 minutes; a member sees only namespaces of projects they can write. *Test:* RBAC
   matrix against the sandbox apiserver.
3. **Lose a control-plane node (P1).** One control-plane machine powers off; `kubectl` and every kubelet keep working
   through the node-local proxies; the cluster turns `degraded: control-plane 2/3`; "Replace node" restores 3/3.
   *Test:* power-off in the sandbox with a 1 request/s `kubectl` loop.
4. **Upgrade one minor (P1).** `ever-one k8s upgrade prod-k8s --to 1.36` runs preflight (deprecated APIs in use,
   add-on compatibility, PDBs, a fresh etcd snapshot), upgrades control-plane nodes one by one, surge-replaces workers,
   and an app behind a Gateway with a PodDisruptionBudget serves throughout. *Test:* load generator, zero 5xx.
5. **Delete with export (P1).** Deleting asks for the cluster name, writes an export (etcd snapshot + manifests) to the
   workspace's backup destination, lists persistent volumes without a backup, destroys only machines it created, and
   leaves BYO servers reset but running. *Test:* fake cloud delete counts; the archive verifies.
6. **A small cluster on own servers (P2).** Three home-lab servers already attached as nodes become a k3s cluster with
   local-path storage. *Test:* k3s provider on `cluster-sandbox`.
7. **Break glass (P2).** One's issuer is unreachable from the cluster; an owner gets a 1-hour admin client certificate,
   every owner is notified, the issuance is audited. *Test:* issuer blocked in the sandbox.

## 3. Decisions

### 3.1 Scope and placement

1. **A managed cluster** = a `p_managed_k8s.clusters` row + machines (H27, or blank servers already attached through H04)
   + Kubernetes installed by the node agent. When ready it **attaches as an H07 `kubernetes` target** through H07's
   in-cluster agent (dial-out, so the API server needs no inbound path from One). Everything deployed into it is H07.
2. **Where clusters may be built:** in a workspace's BYO cloud account (H27 decision 5) or on its own blank servers.
   **On Ever-managed capacity only when staff approve a dedicated customer cluster**: the staff flag
   `managed_k8s_on_platform` is off on the hosted installation; on a self-hosted installation its platform accounts are
   the operator's own.
3. **The provisioner's Kubernetes backend stays separate.** `provisioner-k8s` (scaffold) places agent machines into a
   cluster; H28 builds clusters. A cluster H28 builds may later be registered as a `k8s` provisioner target (the
   dedicated agent cluster, with staff approval); the cluster option `runtime_classes: [gvisor]` installs gVisor
   (Apache-2.0) and its RuntimeClass for that use.

### 3.2 Distribution and host steps

4. **kubeadm is the default distribution** (`k8s-kubeadm`): upstream Kubernetes binaries for any supported minor, the
   upstream one-minor upgrade path, stacked etcd for HA, no vendor OS image, Apache-2.0, and the way the fleet cluster
   is built. **k3s** (`k8s-k3s`, Apache-2.0) is the second provider, for one-node and small clusters (≤ 5 nodes):
   embedded etcd for HA, its bundled extras (ingress, service load balancer, flannel, local storage) disabled so the
   add-on set is the same. Container runtime containerd + runc (Apache-2.0), pinned per minor and verified by SHA-256.
5. **Cluster machines run the agent as the static binary under systemd** (H04 decision 1, second packaging), with no
   Docker Engine; swap off, `overlay` and `br_netfilter` loaded, the sysctls kubeadm requires; OS from H04's supported
   list.
6. **Host steps are agent commands** `k8s.prepare`, `k8s.init`, `k8s.join`, `k8s.upgrade`, `k8s.reset`,
   `k8s.etcd_snapshot`, `k8s.certs_renew` (`node-proto`, additive, advertised in `hello`). Each runs as a transient
   systemd unit with a check/run/clean protocol (`not_started | running | succeeded | failed` + exit code + last 200 log
   lines), so a retried program step never runs an install twice and a restart of One loses nothing.
7. **Versions:** supported = the newest three upstream minors that have a patch release at least 30 days old and pass
   the conformance run (decision 31); new clusters default to the newest supported minor. Patch upgrades run
   automatically in the maintenance window (opt-out); minor upgrades only on request; end-of-life warnings 60, 30 and 7
   days before upstream support ends. A cluster on an unsupported minor keeps running, gets no new add-on versions, and
   can only be upgraded.

### 3.3 Topology and networking

8. **Control plane:** 1 node (non-HA, shown as "development") or 3 or 5 (HA), stacked etcd, spread by an H27 spread
   group and across zones where the provider has them (`spread: required` by machine). Control-plane nodes carry
   `NoSchedule` unless the cluster has no worker pool.
9. **Node pools:** the control-plane pool plus zero or more worker pools; each with size, arch (amd64 or arm64), count
   0–100, labels, taints and `max_surge` (default 1). In v1 every pool uses the cluster's account and region
   (multi-region clusters are refused, Q-H28-8). Pools carry `min`/`max` fields reserved for a later autoscaler.
10. **Address ranges** are explicit and recorded on the cluster and its H07 target: pods `10.244.0.0/16`, services
    `10.96.0.0/12` by default, chosen at create, immutable after, checked against the H26 pool ranges and the private
    network. Cilium's IPAM is set to exactly the pod range (a CNI default pool different
    from the documented range breaks trusted-proxy and NetworkPolicy rules).
11. **API endpoint:** every machine runs `ever-one apiproxy` on `127.0.0.1:6444`, balancing TCP over the control-plane
    nodes' private addresses with a health check every 2 s; `controlPlaneEndpoint` is `api.<cluster id>.k8s.internal:6444`,
    mapped to `127.0.0.1` on every machine, so kubelets survive the loss of any control-plane node. External exposure:
    - `private` (default): 6443 is reachable only from the private network; people use `ever-one k8s proxy` (a local
      listener tunnelled over the agent link, H18 port forwarding) and One uses the in-cluster agent.
    - `public`: 6443 open to `api_allow_cidrs` (required; `0.0.0.0/0` only after a typed confirmation) at
      `api.<cluster>-<ws4>.<k8s zone>`, either DNS records of the control-plane nodes kept healthy by One (never zero
      records) or an H27 provider load balancer.
12. **CNI: Cilium** (Apache-2.0) with kube-proxy replacement, native routing on the provider private network (tunnel
    mode elsewhere), **WireGuard encryption between nodes on** (east-west traffic is encrypted, as in H26), Gateway API
    support on, Hubble off by default. The only CNI in v1 (Q-H28-3).
13. **Storage:** the provider's CSI driver where the provider has block volumes (Hetzner, DigitalOcean, Vultr, Linode,
    Scaleway, OVHcloud, UpCloud, AWS EBS, GCP persistent disk, Azure disk; upstream drivers, Apache-2.0 or MIT, pinned);
    default StorageClass `ever-standard` (ReadWriteOnce, `WaitForFirstConsumer`, encrypted where offered, expandable);
    VolumeSnapshot CRDs and snapshot-controller. Without provider volumes (own servers, bare metal, Proxmox):
    `local-path-provisioner` (Apache-2.0), labelled "node-local, not replicated", or Longhorn (Apache-2.0, replicated)
    when the cluster has ≥ 3 workers and the user opts in (Q-H28-9).
14. **Cloud controller manager:** the provider's (same list, upstream, pinned) for node addresses, zone labels, node
    lifecycle and `Service` type `LoadBalancer`. Without one: kubelet `--node-ip` from agent facts, zone labels from H27
    `zone`, and `LoadBalancer` services through Cilium LB IPAM with L2 announcements on BYO LANs only; elsewhere such a
    Service is refused with "use a Gateway route" (Q-H28-5).

### 3.4 Add-ons

15. **The add-on catalogue** lives in `crates/plugins/managed-k8s/addons/<name>/<version>/` (rendered manifests, or a Helm
    chart reference pinned by digest and rendered by One as H07 renders charts), each with a range of supported
    Kubernetes minors, applied by server-side apply (field manager `ever-one-addons`) through the shared `k8s-apply`
    crate (H07).
    - **Required:** Cilium, CoreDNS, the CSI driver (or local-path), the CCM where one exists, metrics-server (so H07's
      autoscalers work), snapshot-controller, the H07 in-cluster agent.
    - **On by default:** Gateway API CRDs (standard channel) with Cilium's Gateway implementation; cert-manager
      (Apache-2.0) with an HTTP-01 ACME issuer through the Gateway. DNS-01 (wildcards) runs in One through the
      workspace's H06 DNS providers and the certificate arrives as a `kubernetes.io/tls` Secret (H07 decision 16), so
      no DNS token enters the cluster (H06 Q-H06-7); a user's own DNS-01 ClusterIssuer is used when named.
    - **Optional:** CloudNativePG (Apache-2.0) with its barman-cloud plugin, archiving through H29's gateway (on as soon
      as H14 places a database here);
      External Secrets Operator (Apache-2.0, H09); Longhorn; NodeLocal DNSCache.
16. **Every add-on has a smoke check** run after install and upgrade (cert-manager issues a self-signed test
    certificate; a Gateway answers a test route; the CSI provisions, snapshots and deletes a 1 GiB volume; metrics-server
    answers `kubectl top`). A failing check marks the cluster `degraded` with the add-on named; it clears when the check
    passes.

### 3.5 Security and access

17. **One holds the PKI:** cluster CA, front-proxy CA, etcd CA and the service-account signing key are generated by One at
    create; private keys are sealed in `secrets-ever` (bound to the cluster id) and delivered just in time to
    control-plane nodes inside `k8s.init`/`k8s.join` payloads (written with mode `0600`). CAs live 10 years; leaf
    certificates are renewed by `k8s.certs_renew` when fewer than 90 days remain (checked daily) and at every upgrade.
18. **Secrets encrypted at rest** in etcd (`EncryptionConfiguration`, `secretbox` key generated by One), rotated yearly
    and on demand (new key first, rewrite every Secret, drop the old key).
19. **Short-lived credentials.** The API server's structured authentication configuration (JWT authenticator) trusts
    One's per-cluster issuer `https://<api host>/v1/managed-k8s/clusters/<id>/oidc` (discovery + JWKS; ES256 keys
    rotated every 90 days with overlap). `ever-one k8s kubeconfig <cluster>` writes a kubeconfig whose user is an exec
    credential plugin (`client.authentication.k8s.io/v1`) calling `ever-one k8s token <cluster>`, which returns a JWT
    valid **15 minutes**, audience the cluster id, `sub` the One user, `groups` `ever:owners|admins|members|viewers` plus
    H23 project and environment roles. RBAC installed by One: owners and admins → `cluster-admin`; members → `edit` in
    the namespaces of projects they can write (H07 namespaces); viewers → `view`. Every issuance is audited. No
    long-lived credential is ever handed out; `admin.conf` stays on control-plane nodes (root, `0600`).
20. **Break glass:** when the cluster cannot reach One's issuer, an owner or admin may request a client certificate in
    group `ever:break-glass` (bound to `cluster-admin`), valid **1 hour**, signed by the cluster CA through One, audited,
    with a notification to every workspace owner (event `cluster.break_glass`, H17).
21. **Baselines:** Pod Security Admission `restricted` enforced on every namespace One creates (H30 decision 6, H07
    decision 10; system namespaces keep `baseline`; a BYO-relaxed process drops its namespace to `baseline` with an
    audit row as in H07 decision 11); API audit policy at `Metadata` level shipped to H16 logs; kubelet anonymous auth
    off, webhook authorisation, read-only port off, serving-certificate rotation with CSRs approved by One's in-cluster
    agent only when node name and addresses match the node's agent facts. Host hardening is H30.

### 3.6 Lifecycle

22. **Create** (`k8s.create`): validate (quotas, ranges, gate) → machines (children `servers.provision`, H27, or the
    given blank servers) → `k8s.prepare` everywhere → `k8s.init` on the first control-plane node → Cilium → join the
    other control-plane nodes one at a time with an etcd health check between → join workers (10 at a time) → add-ons →
    smoke (a test pod, a Gateway route, a PVC, `/readyz`) → attach as an H07 target → `running`.
23. **Scale and replace:** adding nodes = provision + join; removing = cordon → drain respecting PodDisruptionBudgets
    (30-minute timeout, then `NeedsHuman`) → delete the Node → `k8s.reset` → destroy only machines the cluster created
    (H27 decision 24). "Replace node" = surge-add then remove.
24. **Upgrades, one minor at a time** (`k8s.upgrade`): preflight — target = current minor + 1 (a skip is refused);
    add-on versions exist for the target; deprecated APIs still requested (the API server's
    `apiserver_requested_deprecated_apis` metric) and APIs removed in the target that appear in manifests One applies
    to the cluster (H07 renders of every project placed there) block until acknowledged; PodDisruptionBudgets that would block every
    drain are listed; etcd healthy; a fresh etcd snapshot taken and verified → control-plane nodes one at a time in place
    (`kubeadm upgrade apply` on the first, `upgrade node` on the rest; drain and uncordon around the kubelet; etcd health
    between) → add-ons to versions for the new minor → worker pools one at a time: machines from a cloud account are
    surge-replaced (`max_surge` new nodes at the new version join, old ones drain and go), own servers upgrade in place
    (drain → kubelet, kubeadm, containerd → uncordon) → post-checks (every node Ready at the target, add-on smokes).
    A failure halts at the current node (`NeedsHuman`); rolling the control plane back means restoring an etcd snapshot
    (`k8s.restore`). Patch upgrades use the same program without a minor change.
25. **OS patching** of cluster machines: drain → `host.patch` (H30) → reboot when needed → uncordon, one machine at a time,
    weekly in the maintenance window by default.
26. **Maintenance window** per cluster (H01's `MaintenanceWindow`, decision 28; default Sunday 03:00 UTC for 3 h),
    waited for through H02's window gate (decision 9a): patch upgrades, OS patching and certificate renewals wait for
    it; actions a person starts run at once.
27. **etcd backups:** `k8s.etcd_snapshot` every 6 hours and before every control-plane change, written in the spec 019
    format (tar → zstd → age, to the cluster's age recipient) to the workspace's H15 destination through H15's presigned
    uploads (no destination credential in the cluster, H15 decision 6); 7 days of 6-hourly
    snapshots plus 4 weekly; verified weekly by restoring into a throwaway single-member etcd and comparing key counts.
    `k8s.restore` rebuilds the control plane from a chosen snapshot (disaster recovery) and rejoins the workers.
28. **Delete** (`k8s.delete`): typed cluster name → export (etcd snapshot + every namespaced object as manifests, Secrets
    only with `--include-secrets`, packed in the spec 019 format to the H15 destination and verified) → persistent
    volumes without an H15 backup or H29 archive listed; deleting them needs a typed `--no-export` (H01 decision 11) →
    detach the H07 target → delete provider load balancers and volumes the CCM and CSI created (listed first) →
    destroy machines the cluster created (H27, own-only) → remove DNS records, firewall, network, group, issuer keys →
    tombstone for 7 days (H01). Clusters on own servers run `k8s.reset` and the servers stay nodes.
29. **Health:** API server `/readyz`, etcd health and database size (alarm at 80 % of the 8 GiB quota), node readiness,
    certificate expiry and add-on smokes, read through the in-cluster agent and the node agents; cluster states
    `creating`, `running`, `upgrading`, `degraded` (with reasons), `unreachable`, `deleting`, `failed`.

### 3.7 Billing and testing

30. **Billing (spec 001 D18):** nodes under management at $3/node/month by the node-hour with a $10 minimum per cluster
    per period — the existing billing key `k8s:<id>` and gate `ByoKubernetes` (spec 013 decision 8); the provider bills
    machines in a BYO account to the customer; Ever-managed machines (only with Q-H28-2 approved) at cost (H27 decision
    21). No other cluster fee. H24 owns the meters.
31. **Conformance:** the upstream conformance suite (run by `hydrophone`, Apache-2.0) on the newest supported minor of
    each distribution, nightly on `cluster-sandbox` and weekly on Hetzner in the live tier; a minor becomes "supported"
    only after a green run.

## 4. Plugin and crate surface

| Crate | Tier | Change |
|---|---|---|
| `crates/contracts/k8s-distribution` | T1 | `Distribution` trait: `versions`, `prepare`, `init`, `join`, `upgrade_plan`, `upgrade_node`, `reset` payloads; registry slot |
| `crates/plugins/k8s-kubeadm`, `k8s-k3s`, `k8s-dist-fake` | T4 | distribution providers (config rendering, version matrices) |
| `crates/plugins/managed-k8s` | T4 | clusters, pools, nodes, add-ons, programs, issuer, kubeconfig and token routes, break glass |
| `crates/contracts/node-proto` | T1 | `k8s.*` commands (additive), transient-unit status type |
| `crates/runner-agent` (agent) | — | `k8s` module (transient units, PKI writes, `/etc/hosts` entry), `apiproxy` subcommand |
| `crates/k8s-apply` | T2 | shared server-side-apply client (created by H07, used here) |
| `tools/cluster-sandbox` | — | 3–5 KVM machines for nightly CI (`node-sandbox` images in host mode) |
| `packages/plugins/managed-k8s` | — | clusters list, create wizard, cluster page (pools, nodes, add-ons, versions, upgrades, access) |

## 5. Surfaces

REST: `/v1/managed-k8s/clusters` (create, list, get, update, delete), `…/{id}/pools` (create, update count/labels/taints,
delete), `…/{id}/nodes/{node}/replace`, `…/{id}/upgrade` (`?dry_run=true` returns preflight), `…/{id}/addons`
(enable, disable, versions), `…/{id}/snapshots` (list, take, restore), `…/{id}/kubeconfig`, `…/{id}/token`,
`…/{id}/break-glass`, `…/{id}/oidc/.well-known/openid-configuration` and `…/oidc/jwks` (public).
CLI: `ever-one k8s create|list|get|scale|upgrade|addons|snapshot|restore|delete|kubeconfig|token|proxy|break-glass`.
MCP tools for each; the assistant confirms delete, restore and break glass. Permissions: `k8s:read`, `k8s:manage`
(create, scale, upgrade, add-ons; admins), `k8s:delete` (owners), `k8s:access` (kubeconfig/token, members), `k8s:break-glass`
(owners and admins).

## 6. Acceptance criteria

- **A-H28-1** A 1+2 kubeadm cluster on `cluster-sandbox` is created end to end, passes the conformance quick mode, and
  attaches as an H07 target with its in-cluster agent online.
- **A-H28-2** With 3 control-plane nodes, powering one off keeps a 1 request/s `kubectl` loop and every kubelet working
  (zero failures after one retry); control: a 1-node control plane loses the API.
- **A-H28-3** A one-minor upgrade keeps an app with a PodDisruptionBudget behind a Gateway at zero 5xx; a two-minor jump is
  refused (control: one minor accepted); a deprecated API in use blocks until acknowledged.
- **A-H28-4** A crash at every step of create, upgrade and delete converges exactly once (H02 harness with
  `k8s-dist-fake` and `cloud-fake`).
- **A-H28-5** Tokens expire after 15 minutes; a member gets 403 outside their projects' namespaces and succeeds inside;
  removing a user from the workspace stops issuance at once; the kubeconfig file holds no credential (scan).
- **A-H28-6** A break-glass certificate expires after 1 hour, is audited and notifies every owner.
- **A-H28-7** No CA key, service-account key, encryption key or token appears outside sealed columns (rows, logs, events,
  program state; planted-secret scan with a control).
- **A-H28-8** A broken add-on version degrades the cluster naming it; fixing it clears the condition.
- **A-H28-9** The weekly etcd verification restores a snapshot and matches key counts; `k8s.restore` rebuilds a control
  plane in the sandbox with the objects present.
- **A-H28-10** Delete writes an export that passes spec 019 `verify`, destroys only machines the cluster created (fake
  counts), resets own servers, and refuses unbacked volumes without the typed `--no-export`.
- **A-H28-11** In `private` mode 6443 is unreachable from outside the private network (probe) and `ever-one k8s proxy`
  works; `public` mode refuses empty `api_allow_cidrs`.
- **A-H28-12** Cilium's configured pod pool equals the cluster's recorded pod range (read back from the running config);
  control: a mismatching config is detected.
- **A-H28-13** Node-to-node traffic is encrypted (Cilium reports WireGuard encryption; a capture between machines shows
  only WireGuard UDP).
- **A-H28-14** `k8s-k3s` passes the lifecycle scenarios for 1-node and 3-node clusters.
- **A-H28-15** Live tier (weekly): create 3+2 on Hetzner Cloud, upgrade one minor, delete.
- **A-H28-16** Creating on Ever-managed capacity is refused while `managed_k8s_on_platform` is off; a BYO account is
  accepted (control).
- **A-H28-17** Every action is reachable on REST, CLI, MCP and the console.
- **A-H28-18** Every namespace One creates on a managed cluster enforces Pod Security `restricted` (a pod running as
  root is refused there; the same pod is admitted in a `baseline` system namespace as control).

## 7. Not in this spec (named)

Deploying workloads into clusters, namespaces, Gateway routes for apps, Helm sources (H07); a cluster autoscaler (later;
pools reserve `min`/`max`); clusters spanning regions or providers (later); Windows nodes (not planned); attaching
provider-managed Kubernetes services (H07); GPU operators, service meshes (later); cluster metrics and dashboards
(H16); backups of persistent-volume data (H13, H15); the provisioner's Kubernetes backend and the agent cluster; host hardening (H30); VM-based nodes on One's own hypervisors (H31).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H28-1 | Distribution | Kubeadm by default; k3s for clusters of ≤ 5 nodes when chosen. |
| Q-H28-2 | Managed clusters on Ever-managed capacity (hosted installation) | Off until staff approve a dedicated customer cluster. |
| Q-H28-3 | CNI choice | Cilium only in v1. |
| Q-H28-4 | API exposure default | `private`; `public` needs an allow-list. |
| Q-H28-5 | `LoadBalancer` services without a cloud controller manager | L2 announcements on BYO LANs only; refused elsewhere with "use a Gateway route". |
| Q-H28-6 | Version window | Newest three upstream minors, default newest, each after a green conformance run. |
| Q-H28-7 | Automatic patch upgrades | On, in the maintenance window. |
| Q-H28-8 | Multi-region clusters | Refused in v1. |
| Q-H28-9 | Storage without provider volumes | Local-path by default; Longhorn opt-in with ≥ 3 workers. |
| Q-H28-10 | Credential lifetimes | 15-minute tokens; 1-hour break-glass certificates. |
| Q-H28-11 | Pod Security level for namespaces One creates | `restricted` enforced (H30 decision 6); system namespaces `baseline`. |

## 10. Constitution check

I (a plugin; distributions behind a contract with two real providers and a fake) ✓ · II (kubeadm, k3s, containerd,
Cilium, cert-manager, CloudNativePG, CSI drivers and CCMs are operated software under Apache-2.0 or MIT; linked code adds
nothing new beyond the shared `k8s-apply` crate) ✓ · III (delete exports first; own servers are reset and kept; standard
Kubernetes, nothing proprietary in the cluster) ✓ · IV (cluster, pool, node and program states live) ✓ · VI ✓ · VII
(sandbox and conformance runs, controls on every absence) ✓ · VIII (optional plugin; a self-host without it is unchanged)
✓ · IX ✓ · XII (`docs/platform/managed-kubernetes.md`) ✓ · XIII (D-H0) ✓.
