# Plan H45: sandboxes

Spec: [spec.md](spec.md). Needs H05, H18, H30 phase 1, H58 phases 1–4; H58 phase 6 (templates), H06 (ports), H07
(`sandbox-kube`), H08, H11, H12 (runs), H34 (conditional writes outside `storage-fs`).

## 1. Data model

```sql
-- p_sandboxes
CREATE TABLE p_sandboxes.sandboxes (                     -- sbx_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT NOT NULL, name TEXT,
  kind TEXT NOT NULL DEFAULT 'generic', template_id TEXT, image_digest TEXT, from_snapshot TEXT, pool_id TEXT,
  state TEXT NOT NULL CHECK (state IN ('pooled','creating','running','paused','stopped','failed','destroyed')),
  state_reason TEXT, persistent BOOLEAN NOT NULL DEFAULT false, keep BOOLEAN NOT NULL DEFAULT false, spec JSONB NOT NULL,
  egress JSONB NOT NULL, runtime TEXT NOT NULL, runtime_ref TEXT, isolation TEXT, target_id TEXT, metadata JSONB NOT NULL DEFAULT '{}',
  key_id TEXT, created_by TEXT, start_path TEXT, start_ms INT, checkpoint_seq INT NOT NULL DEFAULT 0,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), last_active_at TIMESTAMPTZ, session_ends_at TIMESTAMPTZ,
  delete_after TIMESTAMPTZ, destroyed_at TIMESTAMPTZ);
CREATE UNIQUE INDEX sandboxes_name ON p_sandboxes.sandboxes (environment_id, name) WHERE name IS NOT NULL AND destroyed_at IS NULL;
CREATE INDEX sandboxes_pool ON p_sandboxes.sandboxes (pool_id) WHERE state = 'pooled';   -- plus (workspace_id, state), (key_id), GIN (metadata)
CREATE TABLE p_sandboxes.ports (sandbox_id TEXT, port INT, auth TEXT NOT NULL, token_hash TEXT, host TEXT NOT NULL UNIQUE,
  scopes TEXT[], created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (sandbox_id, port));
CREATE TABLE p_sandboxes.snapshots (                     -- sbs_…; wraps an H58 msn_ or a pod archive
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, sandbox_id TEXT, name TEXT, kind TEXT NOT NULL CHECK (kind IN ('disk','full')),
  version INT, auto BOOLEAN NOT NULL DEFAULT false, comment TEXT, runtime_ref TEXT NOT NULL, bytes BIGINT,
  state TEXT NOT NULL, expires_at TIMESTAMPTZ, last_used_at TIMESTAMPTZ, created_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_sandboxes.templates (                     -- sbt_…; workspace_id NULL = system
  id TEXT PRIMARY KEY, workspace_id TEXT, name TEXT NOT NULL, kind TEXT NOT NULL, spec JSONB NOT NULL, build_key TEXT,
  image_digest TEXT, machine_template TEXT, state TEXT NOT NULL CHECK (state IN ('building','ready','failed','deleted')),
  error JSONB, created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), UNIQUE (workspace_id, name));
CREATE TABLE p_sandboxes.pools (id TEXT PRIMARY KEY, workspace_id TEXT, environment_id TEXT, template_id TEXT NOT NULL,
  size INT NOT NULL, max INT NOT NULL, auto BOOLEAN NOT NULL DEFAULT false, target INT NOT NULL, claims_ewma REAL NOT NULL DEFAULT 0,
  misses BIGINT NOT NULL DEFAULT 0, updated_at TIMESTAMPTZ NOT NULL DEFAULT now());           -- sbp_…
CREATE TABLE p_sandboxes.runs (                          -- sbr_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, sandbox_id TEXT, repository JSONB NOT NULL,
  base_ref TEXT NOT NULL, branch TEXT NOT NULL, spec JSONB NOT NULL, prompt_sealed TEXT, state TEXT NOT NULL
    CHECK (state IN ('queued','preparing','running','collecting','previewing','succeeded','failed','cancelled')),
  result JSONB, requested_by TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), finished_at TIMESTAMPTZ);
CREATE TABLE p_sandboxes.events (id BIGSERIAL PRIMARY KEY, sandbox_id TEXT NOT NULL, kind TEXT NOT NULL, detail JSONB,
  at TIMESTAMPTZ NOT NULL DEFAULT now());                 -- timeline: exec, files, clocks, policy; kept 30 days
-- p_egress
CREATE TABLE p_egress.policies (subject_kind TEXT CHECK (subject_kind IN ('environment','resource')), subject_id TEXT,
  workspace_id TEXT NOT NULL, policy JSONB NOT NULL, version BIGINT NOT NULL DEFAULT 1, updated_by TEXT,
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (subject_kind, subject_id));
CREATE TABLE p_egress.connectors (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL,
  base_url TEXT NOT NULL, attach JSONB NOT NULL, secret_ref TEXT NOT NULL, allow JSONB NOT NULL, methods TEXT[], paths TEXT[],
  rate_per_minute INT, created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ,
  UNIQUE (workspace_id, name));                           -- egc_…
CREATE TABLE p_egress.node_tables (server_id TEXT PRIMARY KEY, generation BIGINT NOT NULL, hash TEXT NOT NULL,
  applied_generation BIGINT, proxy_state TEXT, updated_at TIMESTAMPTZ NOT NULL DEFAULT now());
-- p_repos
CREATE TABLE p_repos.repos (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT, name TEXT NOT NULL,
  store_prefix TEXT NOT NULL, refs_etag TEXT, bytes BIGINT NOT NULL DEFAULT 0, keep BOOLEAN NOT NULL DEFAULT false,
  last_push_at TIMESTAMPTZ, created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ,
  UNIQUE (workspace_id, name));                           -- rep_…
```

`sealed_columns`: `runs.prompt_sealed`. No secret value is stored here (`secret_ref`, `inject[].secret` are H09
expressions); egress log records live in H16's store. Ids are registered in `ObjectResolvers`.

## 2. Contracts

- **`sandbox`** (T1): `SandboxSpec { source, resources, env, user, start_cmd, ready, on_resume, persistent, clocks,
  isolation_min, egress: EgressPolicy, metadata }`; **`SandboxRuntime`** (`kind()`, `caps(target) -> RuntimeCaps {
  isolation, pause_with_memory, full_snapshot, checkpoints_mount, warm_prepared }`, `create(&mut PgConnection, spec,
  placement) -> RuntimeRef`, `verb(&mut PgConnection, ref, Pause|Resume|Stop|Start|Destroy)`, `open_stream(ref,
  Exec|Files|Watch|Forward) -> Rendezvous`, `snapshot(ref, kind)`, `restore(ref, snapshot)`, `fork(snapshot, n)`,
  `set_policy(ref, policy)`, `hold(ref, name, ttl)`, `ensure_template(spec)`); registry `SandboxRuntimes`; slots
  `Sandboxes` (`create`, `exec_wait`, `write_file`, `read_file`, `destroy`: for other plugins and the `sandbox`
  binding) and `AgentRuns` (`start`, `status`, `cancel`, `events`); `conformance::run(factory)` with S1–S10.
- **`egress`** (T1): `EgressPolicy`, `AllowRule`, `InjectRule`, `Connector`, `Preset` (data files `presets/*.json`,
  `deny/mining.json`), `Verdict`, `LogRecord`; `effective(ceiling, own) -> EgressPolicy` (pure; vectors); slot
  `EgressPolicies` over `PolicySource { for_workload(key) -> Option<EgressPolicy> }` (filled by `egress` for
  environments and resources, by `sandboxes` for sandboxes); `NodeTable { generation, workloads[{ address, key,
  policy, grants[], ca: bool }], connectors[] }`; `conformance::run(dataplane)` with E1–E14.
- **`deploy::workload`**: `Process.egress { mode: Policy|Declared|None, hosts, inject: Vec<InjectRule>, log }` (H44
  declared the first two; new fields default-skipped, so hashes hold). **`edge`**: `RouteAuth::Token { hash }`,
  `RouteAuth::Oauth { scopes }`. **`node-proto`**: `egress.apply { table }`, `egress.lease { workload, grants[] } →
  Secret values` (advertised as `egress`). **`vcs`**: provider `vcs-ever` implements the connection plane and emits
  `source.changed`. **`terminal`**: session kind `sandbox`.
- **Fakes:** `sandbox-fake` (in-memory sandboxes with a scripted clock, faults: slow create, refused pause, lost
  host); `egress-fake` (records the table and scripted verdicts; a dataplane double for unit tests); `vcs-fake`,
  H12 and model fakes for runs.

## 3. Programs and consumers (H02)

| Name | Kind | Steps |
|---|---|---|
| `sandboxes.reaper` | reconcile per workspace; `checkup` on runtime events | `delete_after` and persistent idle limits → destroy; snapshot and checkpoint expiry; orphans (runtime object without a row: reported) |
| runtime event consumer | durable consumer of `machines:*` and pod events | state, `last_active_at`, start path and time, spans, timeline rows, outbox; `expiring` 60 s before a destroy |
| `sandboxes.template_build` | program per build | `gate` → `sandbox` (base, `packages` preset, no secret) → `steps` → `commit` (image to H11's registry) → `machine_template?` (H58) → `ready` |
| `sandboxes.pool` | reconcile per pool | `size` (fixed or auto) → create or destroy members → `wait`; members older than their template are replaced |
| `sandboxes.run` | program per run; group `run:<id>`; semaphores `cancel` | spec decision 34's six steps; `on_cancel` and `on_fail` → `report` → `finish` |
| `sandboxes.checkpoint` | job per sandbox, from host activity events | every 15 active minutes; keeps the newest 5 automatic ones |
| `egress.compile` | job per node, 500 ms debounce | sources → `NodeTable` → `egress.apply`; records the applied generation |
| `repos.expire`, `sandboxes.usage_roll` | schedules | daily; hourly |

Actions write rows and call the runtime inside their transaction (the runtime writes H58 intents or pod
manifests through H07's apply queue); no action calls a host. Answers that wait for a result read the outbox stream.

## 4. The proxy (`crates/egress-proxy`, started as `ever-one egress`)

- **Listeners:** transparent TCP on `<gateway address>:7740` in the host namespace (connections arrive by an
  nftables redirect in each proxied namespace; the original destination is read with `SO_ORIGINAL_DST`); DNS on
  `<gateway address>:53` (`hickory-proto`; upstream = the node's resolver); explicit proxy on `:7741` (clusters,
  functions); control socket `/run/ever-one/egress-ctl.sock` (table, leases, counters). Sockets are passed on at
  an update; the old process drains for 30 s.
- **Connection path:** look up the workload by source address → rate and address-count limits → mining deny list →
  port class → `tls`: read up to 16 KiB of the first handshake message (`rustls`'s acceptor in lazy mode),
  compare server name and pin → splice with `tokio::io::copy_bidirectional`, or, with an `inject[]` rule, terminate
  with a leaf signed by the workload's authority (`rcgen`), connect upstream with `rustls` and public roots, relay
  with `hyper` (HTTP/1.1, HTTP/2), apply the five checks, substitute, redact response headers. Every path ends in
  one `LogRecord`.
- **Pins:** per workload a map `name → {addresses, expires}` and the reverse; ≤ 4,096 entries per workload.
- **Gateway:** host `egress.ever.internal` on the explicit and transparent paths; connector lookup; caller check;
  credential attach; a token bucket per (connector, workload).
- **Git push guard:** on `POST …/git-receive-pack` to a host with `git_refs[]`, parse the command list (the lines
  before the pack data) and refuse the request when any ref is outside the list.
- **Budgets:** bounded everything (connections per workload 1,024; 64 KiB buffers); ≤ 1 ms p99 added to a spliced
  connection's setup; memory ≤ 256 MiB at 10,000 connections. `ever-one loadtest egress` measures it.

## 5. Agent, runtimes, cluster

- **Agent module `egress`:** supervises the proxy; keeps the address table (machines from H58's hook, containers
  from the engine); writes each proxied container's namespace rules (`nft -f` through the namespace file
  descriptor); answers `egress.lease`; reports `proxy_state`.
- **`sandbox-machines`:** maps `SandboxSpec` to H58 `MachineConfig` (owner `sandbox`; `network.egress: proxy`;
  `autostop` from the clocks; `rootfs.persist` from `persistent`; checkpoints as snapshot mounts) and registers the
  socket paths `/v1/checkpoints` and `/v1/policy/network`.
- **`sandbox-kube`:** renders the Pod, its NetworkPolicy and workspace volume (`k8s-render`), streams through H07's
  in-cluster agent, archives the workspace directory to the `storage` contract for `disk` snapshots; the egress
  Deployment (two replicas) with a Service and NetworkPolicy.
- **`repos`:** `GET …/info/refs`, `POST …/git-upload-pack`, `POST …/git-receive-pack`; hydrate packs and refs from
  storage into a scratch directory (a bounded cache), run `git` with `--stateless-rpc`, upload new packs, then write
  refs with `If-Match`; on `412` discard and answer the push as rejected.

## 6. Frontend and SDKs

`packages/plugins/sandboxes` (list, detail tabs, `PolicyEditor`, `NetworkLog` live on H16's tail, `FileBrowser` reusing
H18's components, Templates, Pools, Runs, Browsers) and `packages/plugins/egress` (environment settings card,
connectors, the resource Network tab). SDKs under `sdk/`: generated control clients from `openapi.json`, hand-written
stream clients over the relay's frames, one scenario file (`sdk/scenarios.yaml`) executed by each SDK's test runner.

## 7. Tests

- **Unit:** `effective` and rule matching (vectors, `proptest`); handshake reader on captured messages, malformed
  and split across packets; pin table; the five checks (truth table); the push guard on recorded pushes; clock math.
- **Integration (real Postgres;** `sandbox-fake`, `egress-fake`, `machine-host-fake`, `edge-fake`, VCS, H12 and model
  fakes): spec scenarios; crash injection in every program; pool claims under concurrency; quotas and per-key limits.
- **Conformance:** `sandbox-conformance` (S1 create, exec, destroy; S2 files; S3 port and token; S4 clocks and holds;
  S5 pause, resume; S6 snapshot, fork; S7 checkpoints; S8 template and pool claim; S9 nothing inherited; S10 default
  deny) on the three runtimes; `egress-conformance` (E1 default deny; E2 allowed name; E3 forged server name; E4 raw
  address; E5 private answer; E6 refused name; E7 five checks; E8 placeholder misuse; E9 reload; E10 log; E11 fail
  closed; E12 UDP, ICMP; E13 mail ports; E14 gateway) on the real proxy for containers, machines and pods.
- **Security:** planted-secret scans (workload memory dump, node disk, logs, events) with controls; H30's isolation
  probes from inside a sandbox; fuzzing of the handshake reader, the DNS parser and the push guard (`cargo fuzz`,
  nightly).
- **End to end and load:** the end-to-end demo script (scenarios 1 and 2); console e2e (create → terminal → file → network log → snapshot →
  fork; axe and keyboard); `ever-one loadtest sandboxes` and `loadtest egress` nightly (A-H45-23).

## 8. Phases

1. Contracts, schemas, three plugin skeletons, fakes, both conformance kits on fakes (A-H45-1, 2 partly).
2. The proxy on containers: listeners, resolver, pins, splice, policies, log, reload (A-H45-9, 12, 14).
3. Substitution, the per-workload authority, the gateway and connectors (A-H45-10, 11, 13).
4. Sandbox core on `sandbox-machines`: create, exec, files, clocks, holds, quotas (A-H45-2…4).
5. Ports, pause and resume, snapshots, fork, checkpoints (A-H45-5…7). 6. Templates, system images, pools (A-H45-8).
7. SDKs, CLI, MCP (A-H45-22, 24). 8. Browser sessions; runs; session repositories (A-H45-16…18).
9. `sandbox-kube` and the cluster proxy; tool servers and the `oauth` gate (A-H45-15, 19).
10. Abuse controls, meters, console, load tests, threat model, docs (A-H45-20, 21, 23).
