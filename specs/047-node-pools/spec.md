# Spec H26: Node pools — many servers scheduled as one target

**Parents:** [H03](../024-compute-targets/spec.md) (target kind `node-pool`, placement, `TargetError::Capacity`),
[H04](../025-node-agent/spec.md) (`mesh.apply`, facts, labels, server groups), [H05](../026-node-runtime/spec.md)
(node desired state; decision 2: no engine cluster mode, One's own scheduler), [H06](../027-edge-domains-tls/spec.md)
(per-node edge, `edge.apply`), [target architecture](../hosting/01-target-architecture.md) §4.3 and §7.

---

## 1. What this adds

H05 runs workloads on one server. A **pool** turns several servers into one target: One decides which replica runs on
which node, connects the nodes with an encrypted mesh, gives every service a stable internal name and address, lets
several nodes answer one domain, and moves work off nodes that are drained, patched or lost.

| Piece | Where |
|---|---|
| **Pools**: the `node-pool` target, its member nodes and their states | `compute` plugin (owns servers, targets and the link): `p_compute.pools`, `p_compute.pool_nodes` |
| **The scheduler**: filters, scores, constraints, the recorded explanation | new T2 crate `crates/scheduler` (pure: no IO, no clock) + the `pools.schedule` program in `compute` |
| **Assignments**: which replica of which process runs on which node | `p_compute.assignments`; slot `PoolScheduler` in `crates/contracts/deploy` |
| **The `node-pool` adapter**: `WorkloadTarget` for pools | `target-node` plugin (H05) registers `node-pool` beside `node` |
| **WireGuard mesh**: per-pool addressing, peers distributed by One, key rotation, hubs for NAT'd nodes | agent module `mesh` (kernel WireGuard over netlink); `node-proto` `mesh.apply` (H04 decision 13) |
| **Internal DNS** `<resource>.<env>.internal` and **internal load balancing** (one virtual IP per service) | agent modules `dns` and `services`; new command `services.apply` (`node-proto`, additive, advertised in `hello`, H04 decision 13); `p_compute.services` |
| **Pool-level edge**: several nodes answer one domain (`dns`, `floating-ip`, `provider-lb` modes) | `compute` + H06 `edge.apply` + `dns` providers + H27 capabilities |
| **Cordon, drain, rescheduling on node loss, rolling node maintenance** | programs `pools.drain_node`, `pools.node_lost`, `pools.maintenance` |
| **Replica autoscaling and scale to zero** on nodes and pools (P2) | program `pools.autoscale`; agent module `waker` |

## 2. User scenarios

1. **Three replicas behind one domain (P1).** Pool `fra` has nodes `fra-1..3`. Resource `web` (3 replicas, 512 MiB)
   lands one replica per node; `one-web-shop.ever.app` resolves to the three edge nodes; every node's edge reaches every
   replica over the mesh. *Test:* an end-to-end run on a 3-node `node-sandbox` pool with `cloud-fake` DNS.
2. **A node is powered off (P1).** Within 60 s `fra-2` is `lost`, its record leaves the domain, its stateless replica
   starts elsewhere, and `web` has 3 ready replicas again in under two minutes; its database member is not moved by the
   scheduler (H29 fails over). *Test:* sandbox power-off, timeline from events.
3. **"Why is it on this node?" (P1).** Per replica: the nodes considered, the filter that rejected each, the score
   breakdown of the rest. *Test:* explanation equals a recomputation from the stored snapshot.
4. **Unschedulable (P1).** 64 GiB requested on 16 GiB nodes: `pending` with "memory: 3 of 3 nodes too small", an
   `pool.unschedulable` event after 10 minutes (H17), placed without user action once a large node joins. *Test:* fake
   clock.
5. **Drain for maintenance (P1).** `ever-one pools drain fra fra-2` under 200 requests/s moves each replica
   create-before-destroy with zero failed requests; a process bound to a local volume blocks the drain and is named;
   a database primary on `fra-2` is switched over first (H29 hook). *Test:* load generator, blocker list.
6. **Cross-node call (P1).** A worker on `fra-1` calls `api.production.internal:8080`, served by replicas on `fra-2`
   and `fra-3`; a replica that turns unready gets no new connections within 2 s. *Test:* endpoint propagation probe.
7. **Rolling patch (P2).** `ever-one pools maintenance fra --kind os-patch` reboots one node at a time and halts at the
   first node that does not come back healthy. *Test:* a fault-injected node halts the run.
8. **A home-lab box joins (P2).** A NAT'd node reaches peers through a hub; internal names resolve on it. *Test:*
   sandbox with inbound blocked.

## 3. Decisions

### 3.1 Pools and membership

1. **A pool is a target of kind `node-pool`** (H03 decision 4) backed by `p_compute.pools` and `p_compute.pool_nodes`.
   Members are servers (H04) of the pool's workspace, or of the platform service workspace for Ever-managed shared
   capacity (H27 decision 5). Membership is an explicit list or a server-group selector (H04 decision 18) evaluated on
   every label change. **A server is in at most one pool**; its own `node` target then refuses placement with "server
   `fra-2` is in pool `fra`; place on the pool", so capacity is counted once.
2. **Node states:** `joining` → `accepting` ⇄ `cordoned`; `draining` → `drained`; `suspect` and `lost` come from
   health; `leaving` on removal. Only programs (H02) change states; each change is an outbox event on topic `pools`
   and, when a person asked for it, an audit row.
3. **Size:** 1–100 nodes per pool in v1 (A-H26-11 sets the budget); the number of pools per workspace is an H24 quota.
4. **Joining** (`pools.join_node`): the agent advertises `mesh.apply` and `services.apply`; facts show kernel WireGuard
   (built in from 5.6; H04 requires ≥ 5.10) and the node's addresses and routes → One allocates the node's mesh address
   and container subnet → `mesh.apply` on the new node and every peer → wait for a handshake with at least one peer
   (60 s) → `accepting`. A failed join leaves the node out of the pool with the reason.

### 3.2 The scheduler

5. **A pure library** `crates/scheduler`: `schedule(snapshot, requests) -> Decisions`. The snapshot holds nodes
   (allocatable, labels, taints, zone, arch, image digests present, host ports in use, local volumes held, state,
   `score_offset`), current assignments and in-flight ones. Same input, same output: no clock, no randomness.
6. **Requests, not limits.** CPU millicores and memory MiB come from the workload's `resources` (H01 decision 12);
   defaults when absent are 100 m and 128 MiB. Allocatable = capacity − system reserve (max(5 %, 250 m) CPU,
   max(5 %, 512 MiB) memory, per pool) − agent and edge reserve. H05 enforces limits.
7. **Filters (hard),** in this order, each counted in the explanation: node state `accepting`; agent capability;
   architecture (the image's manifest platforms against the node's arch); CPU, with `cpu_overcommit` (1.0 on platform
   pools, up to 4.0 on BYO pools); memory (never overcommitted); ephemeral storage; GPU; `node_selector` labels;
   taints and tolerations (`key=value:NoSchedule`); host-port conflicts for layer-4 exposures (H06 decision 16);
   volume locality (a process with a local volume goes where the volume is, H13); `spread: required` by topology key
   `node`, `zone` or `region` (zone = H27's `zone`, or the node label `ever.zone` on own servers, H04); sandboxed
   runtime (H30); at most 110 processes per node.
8. **Scores** (each component 0–100, weighted sum, higher wins): `binpack` (pool default; requested after placement
   ÷ allocatable, mean of CPU and memory) or `spread` (its inverse); the replica-spread term (−40 per replica of the same
   process already on the node, −15 per replica in the same zone) unless the process sets `spread: none`; balance
   (−20 × |CPU utilisation − memory utilisation|); image locality (+10 when the digest is on the node); preferred
   labels (+weight); the node's `score_offset` (−50…+50, set by an owner or staff); in-flight starts count as
   allocated. Ties break by the order of `sha256(resource id ‖ node id)`, so a plan is reproducible.
9. **Spread defaults:** replicas ≥ 2 get `spread: preferred` across nodes with `max_skew: 1`; members flagged
   `ha_member` (H29 standbys and replicas) get `spread: required` by `node` and preferred by `zone`. When capacity
   forces co-location the resource gets condition `SpreadDegraded`.
10. **One scheduling program per pool** (`pools.schedule`, exclusivity group `pool-scheduler`, mode `Queue`, H02
    decision 7): decisions are serialised, and the capacity they take is written in the same transaction as the
    assignment rows, so two deploys never book the same memory.
11. **Explanation:** every assignment stores `decision { chosen, snapshot_generation, candidates[≤ 50] { node, passed,
    failed_filter, scores { … } } }`, shown as "Why this node?" and returned by `ever-one pools explain <resource>`.
12. **Unschedulable:** condition `Unschedulable` with counts per filter ("memory: 3 nodes too small; arch: 1 node is
    arm64"); retried on every capacity change (join, uncordon, assignment removed) and every 60 s; event
    `pool.unschedulable` after 10 minutes, resolved automatically.
13. **No automatic rebalancing** of running replicas. `pools.rebalance` computes a move plan (an H03 `Plan`, shown
    first) and executes it create-before-destroy with `max_unavailable: 0`.
14. **Scale-out from a template (P2):** a pool may name a server template (H27: account, size, region, image) and
    `max_nodes`; "Add node" creates a server through H27 and joins it. Automatic scale-out after 5 minutes of
    `Unschedulable` exists but is **off by default** (Q-H26-5).

### 3.3 The mesh

15. **Kernel WireGuard**, interface `ever0`, UDP 51820 (per pool). The private key is generated on the node and never
    leaves it (`/var/lib/ever-one/mesh/key`, mode `0600`); the public key travels in facts.
16. **Addressing per pool, allocated by One:** `mesh_cidr` (default `10.207.0.0/16`, one /32 per node);
    `container_cidr` (default `10.208.0.0/12`, one /20 per node, of which each environment network on that node gets a
    /26 — H05 decision 5 networks gain explicit subnets on pooled nodes); `vip_cidr` (default `10.206.0.0/16`, one
    address per service). At pool creation and at every join the ranges are checked against the addresses and routes
    each node reports; a collision refuses with the overlapping prefix named. Installation defaults are configurable
    (`ONE_POOL_DEFAULT_RANGES`).
17. **Peers:** `mesh.apply { generation, address, listen_port, peers[{ public_key, endpoint, allowed_ips: [mesh /32,
    container /20], keepalive }], routes[] }` — full state, generation-guarded like H05 decision 7. The endpoint is the
    provider private-network address when both nodes share one (H27 decision 15), else the public address (IPv6
    preferred when both have it). `keepalive` is 25 s when either side is NAT'd, off otherwise.
18. **NAT'd nodes:** a node with no reachable endpoint (no public address in facts, or One's reachability probe fails)
    is `nat`. It peers only with up to three **hubs** (accepting nodes with a public endpoint, spread over zones, lowest
    load first); traffic between two NAT'd nodes routes through a hub, which forwards only between mesh peers. A pool
    whose nodes are all NAT'd is refused ("at least one node needs a public endpoint").
19. **Encrypted everywhere:** all node-to-node traffic of a pool goes through WireGuard, including over provider
    private networks. The host firewall (H04 baseline, H30) and the provider firewall (H27 decision 14) open the mesh
    port only to the pool's peer endpoints.
20. **Key rotation** every 90 days and on demand, node by node: the node makes a new key, reports it, peers receive it
    in the next generation; each pair sees at most one handshake gap (< 2 s). Removing a node removes its peer entry on
    every other node before its row goes.
21. **Mesh health:** each agent reports the last-handshake age per peer; a pair above 180 s while both nodes are online
    raises pool condition `MeshDegraded` naming the pair.

### 3.4 Internal DNS and load balancing

22. **Names:** `<resource>.<env>.internal` (the resource's primary process), `<process>.<resource>.<env>.internal`,
    `endpoints.<resource>.<env>.internal` (A records of ready endpoints, for clients that balance themselves), and the
    database names H29 defines (`<db>.<env>.internal`, `<db>-ro.<env>.internal`). A container resolves names of its own
    project-environment and of environments its resources reference (H09); every other `.internal` name is NXDOMAIN.
23. **A DNS responder in the agent** (`hickory-server`, MIT/Apache-2.0) listens on each environment network's gateway
    address; containers on pooled nodes use it as their DNS server, and other names are forwarded to the host's
    resolvers. Service names answer with the service VIP (TTL 30 s); `endpoints.*` with TTL 5 s; `.internal` queries
    never leave the node.
24. **Service VIPs:** one per (environment, resource, process), stable for the service's life. Every pooled node that
    runs any process of the environment receives `services.apply { generation, services[{ vip, ports[{ port,
    protocol }], affinity, endpoints[{ ip, port, node, ready }] }] }` and programs nftables DNAT (`numgen random mod N`
    over ready endpoints; `jhash` of the client address when `affinity: client-ip`). TCP and UDP; no user-space proxy on
    the data path.
25. **Readiness drives endpoints:** H05 readiness reports reach One, which pushes the changed endpoint set to affected
    nodes within 2 s (p99); the agent that owns an endpoint removes it locally the moment it turns unready, without
    waiting. Offline, a node keeps its last table (H04 decision 12).
26. **Environment isolation by default:** nftables on every pooled node drops traffic between different
    project-environments unless one references the other (H09); H30 adds finer rules. Container traffic between nodes is
    routed inside the mesh without NAT, so a receiver sees the real source address.
27. **The edge uses endpoints, not VIPs:** on pooled nodes H06 routes get the replica endpoint list across the mesh, so
    H05's graceful upstream switching (H06 decision 2) keeps working during rollouts and drains.
27a. **Internal TLS for pools** (H26 owns it for pools, H07 for clusters, H30 decision 9a states the policy): traffic
    between pooled nodes is always encrypted by the mesh (decisions 15–21), so service-to-service TLS is optional. A
    port marked `internal_tls` (the workload field H07 decision 16 uses) gets a certificate for its `.internal` names
    from a per-pool CA whose key One keeps sealed, renewed at two thirds of its 30-day life; the CA bundle is mounted
    (H13 file mount) into `depends_on` consumers with `SSL_CERT_FILE`, and H09's reference resolves to `https://`.

### 3.5 Pool-level edge

28. **Edge nodes** are nodes labelled `ever.edge=true` (default: every accepting node with a public address). Each runs
    the H06 edge with the pool's whole route set and can serve every route.
29. **Edge modes** (`edge_mode` per pool):
    - `dns` (default): One publishes A/AAAA records of the healthy edge nodes for generated domains (H06 decision 12) and
      for custom domains in a connected DNS provider (H06 decision 14), TTL 60 s. One probes each edge node
      (`GET /.well-known/ever/edge` with the pool's probe host) every 10 s; 3 failures withdraw its records,
      2 successes restore them; the last record is never withdrawn. Domains without a DNS provider get a CNAME target,
      the pool's generated name `<pool>-<ws4>.edge.<zone>`.
    - `floating-ip`: a provider floating IP (H27 capability `floating_ip`) held by one healthy edge node and moved after
      3 failed probes (target < 30 s).
    - `provider-lb`: a provider load balancer (H27 capability `load_balancer`) over all edge nodes, TCP 80/443
      passthrough, provider health checks, membership kept in sync with the edge nodes.
    - `none`: the user points DNS at nodes they choose.
30. **One certificate per host per pool:** with a DNS provider connected, One issues it by DNS-01 (H06: DNS-01 runs in
    One, so the DNS token never reaches a node, Q-H06-7); otherwise an elected issuer edge node obtains it by HTTP-01,
    with `/.well-known/acme-challenge/*` on every other edge node proxied to the issuer over the mesh. The certificate
    and key are sealed in `secrets-ever` (H06's certificate storage) and delivered just in time to every edge node in
    `edge.apply`. Renewal follows the same path; a new issuer is elected when it is lost.

### 3.6 Cordon, drain, node loss, maintenance

31. **Cordon** stops new assignments on a node; running ones stay. **Uncordon** reverses it.
32. **Drain** (`pools.drain_node`): cordon → data-bearing assignments first ask their owner (H29 switchover hook,
    H13 volume move where the volume kind allows it); those with no owner answer are **blockers**, listed by name →
    movable replicas move create-before-destroy (schedule elsewhere, start, wait ready, swap endpoints and upstreams,
    stop the old one with its grace period), honouring `min_available` (default replicas − 1 when replicas ≥ 2) →
    `singleton`/`recreate` processes stop then start elsewhere → `drained`. Default timeout 30 minutes per node.
    `--force` stops blockers after a typed confirmation and an audit row; it never deletes a volume.
33. **Node loss:** link silent ≥ 15 s → `suspect` (no new assignments); ≥ `node_loss_grace` (default 60 s, 30–600) →
    `lost` → `pools.node_lost`: stateless replicas are rescheduled at once (a duplicate during a partition is accepted
    for stateless processes); **singletons wait for confirmation** that the node is down (H27 power state `off` or
    `missing`, the node reconnecting and stopping them, or a person confirming) unless the process sets
    `singleton_failover: after-grace`; **data-bearing processes are never rescheduled**: node loss never moves
    data-bearing work. Only a kind that declares its own recovery acts (H29 failover to a standby); H26 relies on no
    replicated volumes (H13 has none; a later storage spec). Everything else turns `failed` with reason `node-lost` and
    an H17 event.
34. **A returning node** gets a desired state without the moved processes; the stale-generation guard (H05 decision 7)
    stops them. It becomes `accepting` again automatically when `auto_rejoin` is on (default) and its mesh handshakes
    succeed.
35. **Rolling maintenance** (`pools.maintenance`), kinds: `os-patch` (agent `host.patch`, H30: security updates and a
    reboot when required), `agent-upgrade` (H04 update scoped to the pool), `recycle` (H27: create a replacement from the
    pool template, join it, drain and delete the old server). `max_parallel` 1 by default. Per node: drain → act → wait
    healthy (agent back, handshakes, processes ready) → uncordon → wait 2 minutes of a stable pool → next. The run
    halts at the first failure (`NeedsHuman`, H02 decision 8). Automatic runs use the pool's `MaintenanceWindow` (H01
    decision 28) and wait through H02's window gate (decision 9a); nodes holding a database primary also wait for that
    database's window (H29 decision 31).
36. **Removing a node** from a pool = drain → remove its peers everywhere → `leaving` → row gone. The server stays (it
    becomes a plain `node` target); deleting the server is H04/H27.

### 3.7 Visibility

37. **Pool page:** nodes with state, allocatable vs requested CPU and memory, the mesh matrix (handshake ages), edge
    health per node, assignments per node, active programs (H02 timeline). Topic `pools` (workspace-scoped) carries
    `id, node, state, condition, generation, updated_at` only.
38. **Metrics:** `one_pool_schedule_seconds` (histogram), `one_pool_unschedulable`, `one_pool_nodes{state}`; agent
    `ever_mesh_handshake_age_seconds{peer}`, `ever_services_endpoints{ready}`, `ever_dns_queries_total{result}`.

### 3.8 Autoscaling and scale to zero on nodes and pools (P2)

39. **Replica autoscaling** for `node` and `node-pool` targets (H07 maps the same setting to Kubernetes autoscalers):
    per process `autoscale { min, max ≤ 50, cpu_target_pct (70), memory_target_pct (optional) }`. One averages the
    agents' 15 s container stats (H16 series) per process over 1 minute: above target for 2 minutes → add replicas (at
    most doubling, capped by `max` and by what the scheduler can place — `Unschedulable` stops scale-out); below 60 % of
    target for 10 minutes → remove one replica, at most every 5 minutes, never below `min`. A change bumps the resource's
    placement generation (no new release) and records its reason (event `resource.scaled`).
40. **Scale to zero** (routed HTTP processes only; opt-in `sleep_after` ≥ 5 minutes): after `sleep_after` with no request
    counted by the edge, the agent stops the replicas and points the route at its local **waker**. The first request is
    held (up to 30 s, then 503 with `Retry-After`) while the agent starts one replica from its last desired state, waits
    for readiness, switches the upstream back and replays the held requests (event `resource.woke`). On pools the waker
    runs on the node holding the sleeping assignment; other edge nodes reach it over the mesh. Workers, singletons and
    data-bearing processes never sleep.

## 4. Plugin and crate surface

| Crate | Tier | Change |
|---|---|---|
| `crates/scheduler` | T2 | new: snapshot, requests, filters, scores, explanation; property-test harness |
| `crates/contracts/deploy` | T1 | `PoolScheduler` slot (`preview`, `commit`, `assignments_for_node`); types `Assignment`, `Decision` |
| `crates/contracts/node-proto` | T1 | `mesh.apply` payload (H04 named it), new `services.apply`, facts: interfaces, routes, WireGuard public key, image digests |
| `crates/plugins/compute` | T4 | pools, pool nodes, assignments, services; programs `pools.*`; edge probes; fills `PoolScheduler` |
| `crates/plugins/target-node` | T4 | `node-pool` adapter: workload → requests → `preview` (plan) → `commit` → per-node apply via the H04 dispatcher |
| `crates/runner-agent` (agent) | — | modules `mesh` (`rtnetlink` + `netlink-packet-wireguard`, MIT), `services` (nftables through the `nftables` crate, MIT/Apache-2.0, driving `nft`), `dns` (`hickory-server`) |
| `crates/compute-conformance` | T6 | `node-pool` wired against a 3-node `node-sandbox` pool |
| `packages/plugins/compute` | — | pool pages, "Why this node?" panel, drain and maintenance dialogs |

## 5. Surfaces

REST (the `compute` plugin's prefix): `/v1/compute/pools` (create, list, get, update, delete),
`/v1/compute/pools/{id}/nodes` (add, remove), `/v1/compute/pools/{id}/nodes/{server}/{cordon|uncordon|drain}`,
`/v1/compute/pools/{id}/maintenance`, `/v1/compute/pools/{id}/rebalance` (`?dry_run=true` returns the plan),
`/v1/compute/pools/{id}/rotate-keys`, `/v1/compute/resources/{id}/assignments` (with explanations). CLI: `ever-one pools
create|list|get|add-node|remove-node|cordon|uncordon|drain|maintenance|rebalance| explain|rotate-keys`. MCP tools for
each action; the assistant confirms `drain --force`, `remove-node` and `maintenance`. Permissions: `pools:read`,
`pools:manage` (create, membership, settings; admins by default), `pools:operate` (cordon, drain, maintenance,
rebalance). Members without access get 404 (tenancy rule).

## 6. Acceptance criteria

- **A-H26-1** Scenario 1 and 2 on a 3-node sandbox pool: one replica per node; after a node is powered off its edge
  records are withdrawn within 30 s and the resource has 3 ready replicas again within 120 s.
- **A-H26-2** No decision violates a hard filter (property test over 10,000 random snapshots); a known-good control
  that disables the memory filter makes the checker report violations.
- **A-H26-3** Determinism: the same snapshot gives the same decisions (property test); ties follow decision 8.
- **A-H26-4** Replicas ≥ 2 never share a node while another accepting node fits (property test); forced co-location
  sets `SpreadDegraded`.
- **A-H26-5** Every assignment has an explanation equal to a recomputation from its stored snapshot.
- **A-H26-6** On a 5-node sandbox an endpoint change reaches every node's service table in ≤ 2 s p99; an unready
  endpoint receives no new connection after that (connection counter on the endpoint).
- **A-H26-7** Internal names resolve on every pooled node; another project's names are NXDOMAIN (control: a name of the
  same project resolves); no `.internal` query leaves the node (upstream resolver log empty).
- **A-H26-8** A container of environment A cannot reach a VIP or container address of environment B (control: a
  referenced environment can).
- **A-H26-9** Node-to-node traffic is encrypted: a capture on the provider-facing interface shows only UDP to the mesh
  port between nodes (control: the same request is visible in clear on `ever0`); a NAT'd node is reachable through a
  hub; a key rotation interrupts each pair for < 2 s.
- **A-H26-10** Drain under 200 requests/s: zero failed requests for a 3-replica resource; blockers are named;
  `--force` writes an audit row; control: a `recreate`-only resource shows the expected gap.
- **A-H26-11** Scheduling 1,000 processes on 100 nodes takes < 1 s p99 on CI hardware; join of the 100th node completes
  in < 60 s on the fake agent fleet.
- **A-H26-12** Node loss: stateless replicas are rescheduled ≤ 120 s after power-off; with the node partitioned but
  running, a `singleton` never runs twice under `wait-confirmation` (sampled every second); a data-bearing process is
  not moved.
- **A-H26-13** A returning node stops its moved processes without any user action (inventory diff).
- **A-H26-14** Maintenance touches one node at a time, halts on the injected failure, and a database primary on a
  node is switched over before that node drains (H29 hook observed by the fake engine driver).
- **A-H26-15** Edge modes on `cloud-fake`: `dns` withdraws and restores per decision 29 and never publishes zero
  records; `floating-ip` moves in < 30 s; `provider-lb` membership follows the edge nodes; a multi-edge host gets one
  certificate, present on every edge node, with the HTTP-01 challenge answered through a non-issuer node.
- **A-H26-16** An overlapping range is refused naming the prefix (control: a free range is accepted).
- **A-H26-17** `compute-conformance` passes on `node-pool`; H05's `node` results are unchanged.
- **A-H26-18** Under a CPU load test a process scales from 2 to ≥ 4 replicas within 3 minutes and back to `min` in
  5-minute steps after the load stops; a sleeping process answers its first request within the hold time without an
  error (test image ready in < 5 s); control: with the waker disabled that request fails.
- **A-H26-19** An `internal_tls` port on a pool serves a certificate for its `.internal` names that a `depends_on`
  consumer verifies with the mounted bundle (control: a consumer without the bundle fails verification); a node lost
  with a data-bearing process leaves it `failed` and never starts it elsewhere (control: a stateless replica moves).

## 7. Not in this spec (named)

The engine's own cluster mode (never: H05 decision 2); networked `shared` volumes across pool nodes and replicated
node volumes (a later storage spec; until then H13 refuses `shared` on node targets, Q-H13-12); VM-layer private
networks, load balancers, floating IPs (H32); network policy beyond environment isolation (H30); Kubernetes scheduling
(H07, H28); database failover and member rebuilds (H29); volume moves (H13); installation-wide agent
rollouts (H04); provider APIs (H27); one resource over several pools, latency-aware cross-region scheduling, UDP hole
punching between NAT'd nodes (later).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H26-1 | Default address ranges | `10.207.0.0/16` mesh, `10.208.0.0/12` containers, `10.206.0.0/16` VIPs; collision-checked per node; installation-configurable. |
| Q-H26-2 | How long before a silent node is `lost` | 60 s (`suspect` at 15 s); per pool 30–600 s. The H04 link sends a frame at least every 5 s, which this needs (Q-H04-7). |
| Q-H26-3 | Traffic between two nodes behind NAT | Through up to three hubs; no hole punching. |
| Q-H26-4 | Default pool-level edge | `dns` (no extra provider cost, works on every provider and on BYO servers). |
| Q-H26-5 | Automatic scale-out when unschedulable | Exists, off by default; manual "Add node" from the template is on. |
| Q-H26-6 | CPU overcommit | 1.0 on platform pools; BYO pools may set up to 4.0. Memory is never overcommitted. |
| Q-H26-7 | Default east-west policy | Isolation per project-environment, opened by references; H30 adds rules. |
| Q-H26-8 | Singletons on node loss | Wait for confirmation that the node is down (at most one copy beats availability); per process `after-grace`. |
| Q-H26-9 | Pool size limit | 100 nodes in v1. |
| Q-H26-10 | Static mesh key rotation period | 90 days, plus on demand and on node removal. |
| Q-H26-11 | Autoscaling and sleep defaults | CPU target 70 %; out after 2 min, in after 10 min one step per 5 min; scale to zero off, ≥ 5 min idle, 30 s hold. |

## 10. Constitution check

I (scheduler as a T2 library; pools in `compute`, the adapter in `target-node`, meeting through the `PoolScheduler`
slot; no plugin edge) ✓ · II (`hickory-server`, `rtnetlink`, `netlink-packet-wireguard`, `nftables` crate: MIT or
Apache-2.0; kernel WireGuard and `nft` are executed, not linked) ✓ · III (moved and removed nodes keep their volumes;
assignments and explanations exportable) ✓ · IV (pool, node and assignment changes live through the outbox) ✓ · V
(A-H26-6, A-H26-11 budgets) ✓ · VI ✓ · VII (property tests and sandbox e2e, each absence with a control) ✓ · VIII
(no new required service; a single-node install never creates a pool) ✓ · IX (every action on four surfaces) ✓ · XII
(docs page `docs/platform/pools.md` describes only what ships) ✓ · XIII (D-H0) ✓.
