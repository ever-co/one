# Plan H28: managed Kubernetes

Spec: [spec.md](spec.md).

## 1. Data (`managed-k8s` plugin, schema `p_managed_k8s`)

```sql
CREATE TABLE p_managed_k8s.clusters (
  id TEXT PRIMARY KEY,                           -- kc_…
  workspace_id TEXT NOT NULL, name TEXT NOT NULL,
  distribution TEXT NOT NULL CHECK (distribution IN ('kubeadm','k3s','fake')),
  version TEXT NOT NULL, target_version TEXT,
  account_id TEXT, region TEXT,                  -- H27 cloud account; NULL when built on own servers
  pod_cidr CIDR NOT NULL, service_cidr CIDR NOT NULL,
  api_exposure TEXT NOT NULL DEFAULT 'private' CHECK (api_exposure IN ('private','public')),
  api_allow_cidrs CIDR[] NOT NULL DEFAULT '{}', api_endpoint_mode TEXT CHECK (api_endpoint_mode IN ('dns','provider-lb')),
  api_host TEXT, target_id TEXT,                 -- H07 target once attached
  pki_sealed TEXT NOT NULL,                      -- sealed bundle: CAs, SA key, front-proxy, etcd CA
  encryption_keys_sealed TEXT NOT NULL,          -- secretbox keys, newest first
  issuer_keys_sealed TEXT NOT NULL,              -- ES256 issuer keys with kid and not_after
  age_recipient TEXT NOT NULL,                   -- for etcd snapshots and exports (spec 019)
  backup_destination TEXT,                       -- H15 destination id
  maintenance_window JSONB NOT NULL DEFAULT '{"days":["sun"],"start_utc":"03:00","minutes":180}',
  auto_patch BOOLEAN NOT NULL DEFAULT true, runtime_classes TEXT[] NOT NULL DEFAULT '{}',
  state TEXT NOT NULL CHECK (state IN ('creating','running','upgrading','degraded','unreachable','deleting','failed','deleted')),
  conditions JSONB NOT NULL DEFAULT '[]', generation BIGINT NOT NULL DEFAULT 0,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  deleted_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX clusters_name ON p_managed_k8s.clusters (workspace_id, name) WHERE deleted_at IS NULL;

CREATE TABLE p_managed_k8s.node_pools (
  id TEXT PRIMARY KEY,                           -- knp_…
  cluster_id TEXT NOT NULL REFERENCES p_managed_k8s.clusters(id),
  name TEXT NOT NULL, role TEXT NOT NULL CHECK (role IN ('control-plane','worker')),
  size TEXT, arch TEXT NOT NULL DEFAULT 'amd64', count INT NOT NULL CHECK (count BETWEEN 0 AND 100),
  min INT, max INT, labels JSONB NOT NULL DEFAULT '{}', taints JSONB NOT NULL DEFAULT '[]',
  max_surge INT NOT NULL DEFAULT 1, spread_group TEXT, image TEXT,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ,
  UNIQUE (cluster_id, name)
);

CREATE TABLE p_managed_k8s.nodes (
  cluster_id TEXT NOT NULL REFERENCES p_managed_k8s.clusters(id),
  server_id TEXT NOT NULL,                       -- p_compute.servers id (read through the compute slot)
  pool_id TEXT NOT NULL, node_name TEXT NOT NULL, version TEXT,
  created_by_cluster BOOLEAN NOT NULL,           -- false for own servers: never destroyed, only reset
  state TEXT NOT NULL CHECK (state IN ('provisioning','preparing','joining','ready','not-ready','draining','removing')),
  joined_at TIMESTAMPTZ, state_changed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (cluster_id, server_id)
);

CREATE TABLE p_managed_k8s.addons (
  cluster_id TEXT NOT NULL REFERENCES p_managed_k8s.clusters(id),
  name TEXT NOT NULL, version TEXT NOT NULL, enabled BOOLEAN NOT NULL, values JSONB NOT NULL DEFAULT '{}',
  state TEXT NOT NULL CHECK (state IN ('pending','installing','ready','failing','removing')),
  last_smoke_at TIMESTAMPTZ, last_smoke_error TEXT,
  PRIMARY KEY (cluster_id, name)
);

CREATE TABLE p_managed_k8s.etcd_snapshots (
  id TEXT PRIMARY KEY, cluster_id TEXT NOT NULL REFERENCES p_managed_k8s.clusters(id),
  reason TEXT NOT NULL, taken_at TIMESTAMPTZ NOT NULL, size_bytes BIGINT, object_key TEXT NOT NULL,
  sha256 TEXT NOT NULL, revision BIGINT, key_count BIGINT, verified_at TIMESTAMPTZ, expires_at TIMESTAMPTZ NOT NULL
);
```

Kubeconfig and token issuances are audit rows (`ever_one_audit::record`), not a table.

## 2. Contracts

`crates/contracts/k8s-distribution`:

```rust
pub trait Distribution: Send + Sync {
    fn id(&self) -> &'static str;                                   // "kubeadm" | "k3s" | "fake"
    fn versions(&self) -> &[VersionMatrix];                         // minor → patch, containerd, addon ranges
    fn prepare(&self, node: &NodeFacts, v: &Version) -> HostStep;   // packages, sysctls, modules, binaries + sha256
    fn init(&self, c: &ClusterSpec, pki: &PkiBundle) -> HostStep;   // first control-plane node
    fn join(&self, c: &ClusterSpec, role: Role, pki: Option<&PkiBundle>) -> HostStep;
    fn upgrade_plan(&self, from: &Version, to: &Version) -> Result<UpgradePlan, DistError>; // refuses skip-minor
    fn upgrade_node(&self, role: Role, first: bool, to: &Version) -> HostStep;
    fn reset(&self) -> HostStep;
}
```

`HostStep { unit_name, files[{path, mode, content | sealed_ref}], script_digest, timeout }` is what the agent runs as a
transient unit; `sealed_ref` contents are fetched just in time over the link and written with mode `0600`.

`node-proto` (additive, advertised in `hello`, H04 decision 13) adds `k8s.run { step: HostStep, idempotency_key }` and
`k8s.status { unit_name }` → `UnitStatus { state, exit_code, log_tail }`, plus `k8s.etcd_snapshot` and `k8s.certs_renew`
as named presets.

## 3. Programs (H02)

| Program | Group / mode | Steps |
|---|---|---|
| `k8s.create` | `cluster:<id>` / Refuse | `validate` → `machines` (children H27 `servers.provision`) → `prepare` (all) → `init` → `cni` → `join_cp` (one at a time, etcd health) → `join_workers` (10 at a time) → `addons` → `smoke` → `attach` (H07 target + in-cluster agent) → `running` |
| `k8s.scale` | `cluster:<id>` / Queue | `diff` → add (provision → prepare → join) / remove (cordon → drain ≤ 30 min → delete Node → reset → destroy own) |
| `k8s.upgrade` | `cluster:<id>` / Refuse | `preflight` → `snapshot` → `cp_nodes` (in place, one at a time) → `addons` → `pools` (surge-replace or in place) → `postcheck` |
| `k8s.patch_os` (schedule, weekly in window) | `cluster:<id>` / Queue | per machine: drain → `host.patch` → reboot → uncordon |
| `k8s.etcd_backup` (schedule, 6 h) | `cluster-backup:<id>` / Queue | snapshot on a healthy control-plane node → stream to H15 destination as spec 019 archive → record → prune expired |
| `k8s.etcd_verify` (schedule, weekly) | — | fetch → restore into a throwaway etcd on a worker → compare key count and revision |
| `k8s.restore` | `cluster:<id>` / Refuse | `confirm` (typed) → stop control plane → restore snapshot on CP-1 → re-init members → rejoin workers → smoke |
| `k8s.delete` | `cluster:<id>` / Supersede | `confirm` → `export` → `volumes_check` → `detach` → `provider_objects` → `machines` (own-only) → `dns_and_keys` → `tombstone` |
| `k8s.health` (reconcile, 60 s) | `cluster-health:<id>` / Queue | read `/readyz`, etcd status and DB size, nodes, cert expiry, add-on smokes → conditions |

## 4. Agent

- `k8s` module: transient units through systemd's D-Bus API (`zbus`, MIT): `StartTransientUnit` with
  `RemainAfterExit=yes`; status from unit properties; `clean` resets failed units; log tail from the journal.
- `apiproxy` subcommand (systemd unit `ever-apiproxy.service`): tokio TCP proxy on `127.0.0.1:6444`, backends = the
  control-plane private addresses from `/var/lib/ever-one/k8s/apiservers.json` (rewritten by `k8s.run`), TCP + TLS
  `/readyz` health checks every 2 s, least-connections, no TLS termination.

## 5. Issuer and access

- `GET …/oidc/.well-known/openid-configuration`, `GET …/oidc/jwks`: public, cacheable 5 min.
- `POST …/token`: caller authenticated as a One user (session, API key with scope `k8s:access`); returns an
  `ExecCredential` JSON with an ES256 JWT (`iss`, `aud` = cluster id, `sub`, `groups`, `exp` = now + 15 min).
- RBAC objects (`ClusterRoleBinding` for `ever:owners`/`ever:admins`/`ever:break-glass`, `RoleBinding`s per project
  namespace for `ever:members:<project>`, viewers) are an add-on (`ever-rbac`) re-applied when memberships change.
- `POST …/break-glass`: CSR generated client-side by the CLI; One signs with the cluster CA for 1 hour; audit + H17.

## 6. Frontend (`packages/plugins/managed-k8s`)

Clusters list; create wizard (account or own servers → region → version → control plane 1/3/5 → worker pools → exposure
→ add-ons → review with machine cost from H27 and the node fee of spec 001 D18); cluster page tabs: Overview (state,
conditions, version, upgrade banner with preflight), Pools and nodes, Add-ons (versions, smokes), Access (kubeconfig
command, members' effective rights, break glass), Backups (snapshots, verify, restore), Settings (window, auto-patch,
exposure). Live through topic `managed-k8s`.

## 7. Tests

- Unit: distribution renderers (golden kubeadm and k3s configs per minor), upgrade-plan refusal of skips, RBAC mapping.
- e2e on real Postgres with `k8s-dist-fake` + `cloud-fake` + the H02 crash harness (A-H28-4, 7, 10, 16).
- `tools/cluster-sandbox`: KVM VMs from `node-sandbox` images on a nightly Linux runner — kubeadm 1+2 and 3+2, k3s 1 and
  3; conformance quick mode; upgrade one minor; power-off of a control-plane VM.
- Live tier: weekly Hetzner 3+2 create → upgrade → delete with the H27 sweeper.

## 8. Phases

1. Contract, fake distribution, plugin skeleton, tables, create/delete on fakes (A-H28-4, 7, 10, 16).
2. kubeadm provider + agent `k8s` module + apiproxy + Cilium + CSI/CCM for Hetzner (A-H28-1, 2, 11, 12, 13).
3. Add-on catalogue and smokes (A-H28-8).
4. Access: issuer, tokens, RBAC add-on, break glass (A-H28-5, 6).
5. Upgrades, OS patching, etcd backups and restore (A-H28-3, 9).
6. k3s provider; CSI/CCM for the other H27 providers (A-H28-14).
7. Console, docs, live tier (A-H28-15, 17).
