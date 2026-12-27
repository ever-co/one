# Plan H26: node pools

Spec: [spec.md](spec.md).

## 1. Data (`compute` plugin migrations)

```sql
CREATE TABLE p_compute.pools (
  id TEXT PRIMARY KEY,                       -- pool_…
  workspace_id TEXT NOT NULL,                -- owner; the platform service workspace for Ever-managed pools
  target_id TEXT NOT NULL REFERENCES p_compute.targets(id),
  name TEXT NOT NULL,
  selector JSONB,                            -- server-group selector (H04), NULL = explicit membership
  mesh_cidr CIDR NOT NULL, container_cidr CIDR NOT NULL, vip_cidr CIDR NOT NULL,
  mesh_port INT NOT NULL DEFAULT 51820,
  strategy TEXT NOT NULL DEFAULT 'binpack' CHECK (strategy IN ('binpack','spread')),
  cpu_overcommit NUMERIC(3,2) NOT NULL DEFAULT 1.00 CHECK (cpu_overcommit BETWEEN 1 AND 4),
  reserve JSONB NOT NULL DEFAULT '{"cpu_pct":5,"cpu_min_m":250,"mem_pct":5,"mem_min_mib":512}',
  node_loss_grace_s INT NOT NULL DEFAULT 60 CHECK (node_loss_grace_s BETWEEN 30 AND 600),
  auto_rejoin BOOLEAN NOT NULL DEFAULT true,
  edge_mode TEXT NOT NULL DEFAULT 'dns' CHECK (edge_mode IN ('dns','floating-ip','provider-lb','none')),
  edge_config JSONB NOT NULL DEFAULT '{}',   -- floating ip / provider lb ids (H27 provider objects)
  template JSONB,                            -- H27 server template for "Add node"
  max_nodes INT NOT NULL DEFAULT 100 CHECK (max_nodes BETWEEN 1 AND 100),
  autoscale_out BOOLEAN NOT NULL DEFAULT false,
  generation BIGINT NOT NULL DEFAULT 0,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX pools_name ON p_compute.pools (workspace_id, name) WHERE deleted_at IS NULL;

CREATE TABLE p_compute.pool_nodes (
  pool_id TEXT NOT NULL REFERENCES p_compute.pools(id),
  server_id TEXT NOT NULL REFERENCES p_compute.servers(id),
  state TEXT NOT NULL CHECK (state IN ('joining','accepting','cordoned','draining','drained','suspect','lost','leaving')),
  mesh_ip INET NOT NULL, container_subnet CIDR NOT NULL,
  wg_public_key TEXT, nat BOOLEAN NOT NULL DEFAULT false, hub BOOLEAN NOT NULL DEFAULT false,
  edge BOOLEAN NOT NULL DEFAULT true, zone TEXT, score_offset INT NOT NULL DEFAULT 0 CHECK (score_offset BETWEEN -50 AND 50),
  taints JSONB NOT NULL DEFAULT '[]', handshakes JSONB NOT NULL DEFAULT '{}',
  state_reason TEXT, joined_at TIMESTAMPTZ, state_changed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (pool_id, server_id)
);
CREATE UNIQUE INDEX pool_nodes_one_pool ON p_compute.pool_nodes (server_id);
CREATE UNIQUE INDEX pool_nodes_mesh_ip ON p_compute.pool_nodes (pool_id, mesh_ip);

CREATE TABLE p_compute.assignments (
  id TEXT PRIMARY KEY,                       -- asg_…
  pool_id TEXT NOT NULL REFERENCES p_compute.pools(id),
  resource_id TEXT NOT NULL, environment_id TEXT NOT NULL, process TEXT NOT NULL, replica INT NOT NULL,
  release_id TEXT NOT NULL, server_id TEXT NOT NULL,
  requests JSONB NOT NULL,                   -- {cpu_m, mem_mib, ephemeral_mib, gpu, host_ports[]}
  state TEXT NOT NULL CHECK (state IN ('placed','starting','running','moving','evicted')),
  data_bearing BOOLEAN NOT NULL DEFAULT false, singleton BOOLEAN NOT NULL DEFAULT false,
  decision JSONB NOT NULL, snapshot_generation BIGINT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX assignments_live ON p_compute.assignments (resource_id, process, replica)
  WHERE state <> 'evicted';
CREATE INDEX assignments_node ON p_compute.assignments (server_id) WHERE state <> 'evicted';

CREATE TABLE p_compute.services (
  id TEXT PRIMARY KEY,                       -- svc_…
  pool_id TEXT NOT NULL REFERENCES p_compute.pools(id),
  environment_id TEXT NOT NULL, resource_id TEXT NOT NULL, process TEXT NOT NULL,
  name TEXT NOT NULL,                        -- <process>.<resource>.<env>.internal
  vip INET NOT NULL, ports JSONB NOT NULL, affinity TEXT NOT NULL DEFAULT 'none',
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX services_vip ON p_compute.services (pool_id, vip) WHERE deleted_at IS NULL;
CREATE UNIQUE INDEX services_name ON p_compute.services (pool_id, name) WHERE deleted_at IS NULL;

CREATE TABLE p_compute.edge_probes (
  pool_id TEXT NOT NULL, server_id TEXT NOT NULL, healthy BOOLEAN NOT NULL,
  consecutive INT NOT NULL, checked_at TIMESTAMPTZ NOT NULL, PRIMARY KEY (pool_id, server_id)
);
```

Platform pools and their servers belong to the platform service workspace (H27 decision 5); the pool's target row is
platform-scoped (`workspace_id IS NULL`, H03 decision 6) and reaches workspaces only through H03 `target_offers`. Address allocation: `mesh_ip` = next free host in
`mesh_cidr`; `container_subnet` = next free /20 in `container_cidr`; VIPs = next free in `vip_cidr`; allocation under
the pool row lock.

## 2. The scheduler crate (`crates/scheduler`)

- Types: `Snapshot { generation, nodes: Vec<NodeView>, assignments: Vec<Placed> }`, `Request { key, cpu_m, mem_mib,
  ephemeral_mib, gpu, arch_set, node_selector, tolerations, host_ports, volume_node, spread, ha_member, singleton }`,
  `Decision { key, outcome: Placed(node) | Unschedulable(FilterCounts), candidates }`.
- `schedule(&Snapshot, &[Request], &Policy) -> Vec<Decision>`: requests sorted (data-bearing, then largest memory, then
  key) and placed one by one against a working copy, so later requests see earlier placements.
- Filters as an ordered `const` table of `fn(&NodeView, &Request, &Working) -> Result<(), Filter>`; scores as weighted
  components returning `ScoreBreakdown` (all integers, no floats, so equality is exact).
- `check(&Snapshot, &[Placed]) -> Vec<Violation>`: the independent checker the property tests use.
- `proptest` (MIT/Apache-2.0) generators for snapshots and requests; benchmark with `criterion` (MIT/Apache-2.0).

## 3. Programs (H02) in `compute`

| Program | Group / mode | Steps |
|---|---|---|
| `pools.join_node` | `pool-node:<server>` / Refuse | `check_caps` → `allocate` → `mesh_new` → `mesh_peers` → `wait_handshake` (60 s) → `accept` |
| `pools.schedule` (reconcile, one per pool) | `pool-scheduler` / Queue | `snapshot` → `decide` (crate) → `commit` (assignments + reservations, one tx) → `apply_nodes` (children: per-node apply through `target-node`) → `wait` (checkup on capacity change, 60 s timer) |
| `pools.drain_node` | `pool-node:<server>` / Refuse | `cordon` → `ask_owners` (event `pool.node_draining`; waits for owner replies ≤ 10 min) → `move` (children per assignment) → `singletons` → `drained`; `on_cancel` uncordon |
| `pools.node_lost` | `pool-node:<server>` / Supersede | `mark_lost` → `reschedule_stateless` → `await_confirmation` (singletons; H27 power state poll every 30 s, or `wake`) → `reschedule_singletons` → `report` |
| `pools.maintenance` | `pool-maint:<pool>` / Refuse | per node: `drain` (child) → `act` (`host.patch` / `agent.update` / H27 recycle child) → `wait_healthy` → `uncordon` → `settle` (2 min) |
| `pools.rotate_keys` | `pool-mesh:<pool>` / Queue | per node: `rekey` → `distribute` → `verify_handshakes` |
| `pools.edge_probe` (schedule, 10 s) | — | probe → update `edge_probes` → DNS / floating IP / LB change when the rule of decision 29 trips |
| `pools.autoscale` (reconcile per resource with `autoscale`) | `autoscale:<resource>` / Queue | read 1-min averages → decide (decision 39) → placement generation bump with reason → wait 30 s |

Node health input: the link's last frame time (H04). `suspect` and `lost` transitions run in a 5 s schedule that reads
`p_compute.servers.last_seen_at`; this needs the link to send a frame at least every 5 s (H04 `ping`; see Q-H26-2).

## 4. Agent modules (`crates/runner-agent`, feature `node`)

| Module | Responsibility |
|---|---|
| `mesh` | create `ever0` (rtnetlink), set key/port/peers (netlink-packet-wireguard), routes for peer container /20s, `ip_forward` only between mesh peers on hubs, handshake ages in facts |
| `services` | translate `services.apply` into one nftables table `ever_svc` (replaced atomically: declare, flush, fill in one `nft -j` batch); local unready endpoints removed immediately; isolation chain `ever_iso` per decision 26 |
| `dns` | `hickory-server` authority for `.internal` built from the service table; listens on each env network gateway; forwards the rest to `/etc/resolv.conf` upstreams |
| `networks` (H05) | pooled nodes create env networks with the /26 subnets One allocated |
| `waker` | per sleeping process: a local HTTP listener the edge route points at; holds requests (≤ 30 s, bounded queue of 1,000), starts one replica from the local desired state, waits readiness, switches the upstream back (`edge.apply` locally), replays; reports `resource.woke` |

## 5. Control-side adapter (`target-node`)

`node-pool` `WorkloadTarget`: `plan` = compile workload → requests → `PoolScheduler::preview` (pure) → H03 `Plan`
with a per-node section; `apply` = `PoolScheduler::commit(resource, generation, key)` → for each affected node, assemble
that node's full desired state (H05 decision 6, including assigned processes from `assignments_for_node`) and send
`apply`; `observe` aggregates per-node observations by assignment; `logs`, `exec`, `metrics` route to the node holding
the replica.

## 6. Frontend (`packages/plugins/compute`)

Pools list; pool detail (nodes table with state and allocatable/requested bars, mesh matrix heat map, edge health,
programs timeline); "Why this node?" side panel on resource process rows; dialogs for drain (blockers preview and typed
`--force`), maintenance (kind, parallelism), rebalance (plan preview). All live through topic `pools`.

## 7. Tests

- Scheduler: property tests (A-H26-2..5), benchmark (A-H26-11).
- Agent: `services` and `dns` unit tests against a fake nft executor and an in-memory resolver; `mesh` against a
  network-namespace fixture in Linux CI.
- `node-sandbox` pools: 3 nodes (scenarios 1–2, 5–6), 5 nodes (A-H26-6), one NAT'd node (scenario 8); `cloud-fake` for
  power states, floating IPs and provider LBs.
- e2e on real Postgres for programs with the H02 crash harness.

## 8. Phases

1. Scheduler crate + property tests + benchmark (A-H26-2..5, 11).
2. Pools, membership, join, mesh (A-H26-9, 16).
3. `node-pool` adapter + `pools.schedule` + assignments + conformance (A-H26-1 partial, 17).
4. Services, DNS, isolation (A-H26-6..8).
5. Pool-level edge modes and certificate issuer (A-H26-15, A-H26-1).
6. Cordon, drain, node loss, maintenance, rebalance (A-H26-10, 12–14).
7. Console + docs `docs/platform/pools.md`.
