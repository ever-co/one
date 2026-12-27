# Plan H46: inference fleet

Spec: [spec.md](spec.md). Constitution check: spec §10. Every phase builds against `fire-fake`, so no phase waits for a
Fire release.

## 1. Data model

```sql
-- p_inference
CREATE TABLE p_inference.nodes (                          -- a facet of p_compute.servers, never a second node object
  server_id TEXT PRIMARY KEY, workspace_id TEXT /* NULL = platform scope */, target_id TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'joining' CHECK (state IN ('joining','installing','preparing','ready','degraded',
    'waiting_approval','waiting_reboot','draining','offline','detached')), state_reason TEXT,
  origin TEXT NOT NULL DEFAULT 'installed' CHECK (origin IN ('installed','adopted')),
  availability TEXT NOT NULL DEFAULT 'always' CHECK (availability IN ('always','intermittent')),
  risky_steps TEXT NOT NULL DEFAULT 'ask' CHECK (risky_steps IN ('auto','ask')), baseline TEXT NOT NULL DEFAULT 'none',
  fire_version TEXT, fire_pin TEXT, api_features TEXT[] NOT NULL DEFAULT '{}', kb_revision TEXT, machine_id TEXT,
  data_path TEXT NOT NULL DEFAULT 'link' CHECK (data_path IN ('local','direct','link','none')), relay_addr TEXT,
  report_id TEXT, profile_hash TEXT, assignment_generation BIGINT NOT NULL DEFAULT 0, disk_budget_gib INT,
  last_seen_at TIMESTAMPTZ, enabled_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ
);
CREATE TABLE p_inference.reports (                        -- cap_…; immutable
  id TEXT PRIMARY KEY, server_id TEXT NOT NULL, taken_at TIMESTAMPTZ NOT NULL, schema_version INT NOT NULL,
  hash TEXT NOT NULL, document JSONB NOT NULL, UNIQUE (server_id, hash) );
CREATE TABLE p_inference.accelerators (                   -- acc_…; rebuilt from the current report
  id TEXT PRIMARY KEY, server_id TEXT NOT NULL, idx INT NOT NULL, vendor TEXT, model TEXT, class TEXT NOT NULL,
  memory_mib BIGINT NOT NULL, usable_mib BIGINT NOT NULL, driver TEXT, backends TEXT[], unified BOOLEAN NOT NULL,
  health TEXT NOT NULL DEFAULT 'ok', UNIQUE (server_id, idx) );
CREATE TABLE p_inference.engines (                        -- eng_…; `kind` is opaque
  id TEXT PRIMARY KEY, server_id TEXT NOT NULL, kind TEXT NOT NULL, version TEXT, origin TEXT NOT NULL,
  state TEXT NOT NULL, UNIQUE (server_id, kind) );
CREATE TABLE p_inference.models (                         -- mdl_…; workspace_id NULL = installation catalog
  id TEXT PRIMARY KEY, workspace_id TEXT, slug TEXT NOT NULL, source TEXT NOT NULL CHECK (source IN ('kb','operator','bundle')),
  kb_revision TEXT, name TEXT NOT NULL, family TEXT, licence TEXT NOT NULL, licence_class TEXT NOT NULL,
  modalities TEXT[] NOT NULL, context_tokens INT, capabilities JSONB NOT NULL DEFAULT '{}', runtimes JSONB,
  verified BOOLEAN NOT NULL DEFAULT false, created_by TEXT, retired_at TIMESTAMPTZ );
CREATE UNIQUE INDEX models_slug ON p_inference.models (coalesce(workspace_id, ''), slug) WHERE retired_at IS NULL;
CREATE TABLE p_inference.artifacts (                      -- mda_…
  id TEXT PRIMARY KEY, model_id TEXT NOT NULL, format TEXT NOT NULL, quantisation TEXT, bits REAL,
  size_bytes BIGINT NOT NULL, digest TEXT NOT NULL, sources JSONB NOT NULL, gated BOOLEAN NOT NULL DEFAULT false,
  unsafe BOOLEAN NOT NULL DEFAULT false, UNIQUE (model_id, digest) );
CREATE TABLE p_inference.cache_entries (                  -- mce_…; server_id NULL = the installation cache
  id TEXT PRIMARY KEY, digest TEXT NOT NULL, location TEXT NOT NULL CHECK (location IN ('installation','node')),
  server_id TEXT, state TEXT NOT NULL CHECK (state IN ('absent','fetching','ready','evicting','failed')),
  size_bytes BIGINT, bytes_done BIGINT NOT NULL DEFAULT 0, pinned BOOLEAN NOT NULL DEFAULT false,
  adopted BOOLEAN NOT NULL DEFAULT false, last_used_at TIMESTAMPTZ, error TEXT );
CREATE UNIQUE INDEX cache_where ON p_inference.cache_entries (digest, coalesce(server_id, ''));
CREATE TABLE p_inference.fits (
  server_id TEXT NOT NULL, request_hash TEXT NOT NULL, profile_hash TEXT NOT NULL, kb_revision TEXT NOT NULL,
  assignment_generation BIGINT NOT NULL, answer JSONB NOT NULL, at TIMESTAMPTZ NOT NULL, PRIMARY KEY (server_id, request_hash) );
CREATE TABLE p_inference.benchmarks (                     -- bch_…; history kept
  id TEXT PRIMARY KEY, server_id TEXT NOT NULL, artifact_digest TEXT NOT NULL, engine TEXT NOT NULL, profile TEXT NOT NULL,
  profile_version INT NOT NULL, settings JSONB NOT NULL, metrics JSONB NOT NULL,
  evidence TEXT NOT NULL CHECK (evidence IN ('verified','derived')), taken_at TIMESTAMPTZ NOT NULL );
CREATE TABLE p_inference.deployments (                    -- runtime row of an inference-deployment resource
  resource_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT NOT NULL,
  target_id TEXT NOT NULL, release_id TEXT, model_id TEXT NOT NULL, spec JSONB NOT NULL, desired INT NOT NULL DEFAULT 1,
  ready INT NOT NULL DEFAULT 0, conditions JSONB NOT NULL DEFAULT '[]', decision JSONB, updated_at TIMESTAMPTZ NOT NULL DEFAULT now() );
CREATE TABLE p_inference.replicas (                       -- inr_…; server_id NULL on Kubernetes (ordinal instead)
  id TEXT PRIMARY KEY, resource_id TEXT NOT NULL, server_id TEXT, ordinal INT, assignment_id TEXT NOT NULL,
  role TEXT NOT NULL DEFAULT 'serving' CHECK (role IN ('serving','standby')),
  state TEXT NOT NULL CHECK (state IN ('planned','fetching','installing','loading','warming','ready','unloaded',
    'draining','removed','failed','offline')), state_reason TEXT, artifact_digest TEXT, engine TEXT, wires TEXT[],
  slots INT, tokens_per_s REAL, loaded_since TIMESTAMPTZ, ejected_until TIMESTAMPTZ, offline_since TIMESTAMPTZ );
CREATE UNIQUE INDEX replicas_place ON p_inference.replicas (resource_id, coalesce(server_id, ordinal::text)) WHERE state <> 'removed';
CREATE UNLOGGED TABLE p_inference.load (                  -- newest load per replica; refilled within 10 s after a crash
  replica_id TEXT PRIMARY KEY, inflight INT NOT NULL, queued INT NOT NULL, slots INT NOT NULL, tokens_per_s REAL, at TIMESTAMPTZ NOT NULL );
CREATE TABLE p_inference.endpoints (                      -- runtime row of an inference-endpoint resource
  resource_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT NOT NULL,
  hosts TEXT[] NOT NULL DEFAULT '{}', exposure TEXT NOT NULL, auth TEXT NOT NULL,
  routes_generation BIGINT NOT NULL DEFAULT 0, conditions JSONB NOT NULL DEFAULT '[]' );
CREATE TABLE p_inference.approvals (                      -- iap_…
  id TEXT PRIMARY KEY, server_id TEXT NOT NULL, run_id TEXT NOT NULL, step JSONB NOT NULL,
  state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','approved','rejected','expired')),
  decided_by TEXT, decided_at TIMESTAMPTZ, created_at TIMESTAMPTZ NOT NULL DEFAULT now() );
CREATE TABLE p_inference.journal (                        -- Fire runs mirrored; kept 180 days
  server_id TEXT NOT NULL, run_id TEXT NOT NULL, seq INT NOT NULL, at TIMESTAMPTZ NOT NULL, kind TEXT NOT NULL,
  step TEXT, safety_class TEXT, result TEXT, detail JSONB, PRIMARY KEY (server_id, run_id, seq) );
CREATE TABLE p_inference.accelerator_time (
  replica_id TEXT NOT NULL, class TEXT NOT NULL, hour TIMESTAMPTZ NOT NULL, loaded_seconds INT NOT NULL,
  busy_seconds INT NOT NULL, PRIMARY KEY (replica_id, hour) );
CREATE TABLE p_inference.settings (                       -- workspace_id '' = the installation
  workspace_id TEXT PRIMARY KEY, models_allow JSONB NOT NULL DEFAULT '"verified"', cache JSONB NOT NULL DEFAULT '{}',
  share_benchmarks BOOLEAN, fire_channel TEXT, licence_acks JSONB NOT NULL DEFAULT '[]', host_privileges_ack_by TEXT,
  allow_unsafe_formats BOOLEAN NOT NULL DEFAULT false );
-- p_inference_gateway (spec 017 v1, phase 4; expand migrations)
CREATE TABLE p_inference_gateway.keys (                   -- ink_…
  id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, owner_kind TEXT NOT NULL, owner_id TEXT NOT NULL, name TEXT NOT NULL,
  hash BYTEA NOT NULL UNIQUE, prev_hash BYTEA, prev_until TIMESTAMPTZ, endpoints TEXT[] NOT NULL DEFAULT '{}',
  aliases TEXT[] NOT NULL DEFAULT '{}', class TEXT NOT NULL DEFAULT 'interactive', limits JSONB NOT NULL DEFAULT '{}',
  budgets JSONB NOT NULL DEFAULT '{}', expires_at TIMESTAMPTZ, labels JSONB NOT NULL DEFAULT '{}', created_by TEXT,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), revoked_at TIMESTAMPTZ );
CREATE TABLE p_inference_gateway.routes (
  endpoint_id TEXT NOT NULL, alias TEXT NOT NULL, generation BIGINT NOT NULL, route JSONB NOT NULL, PRIMARY KEY (endpoint_id, alias) );
CREATE UNLOGGED TABLE p_inference_gateway.rate_windows (
  scope TEXT NOT NULL, window_start TIMESTAMPTZ NOT NULL, requests BIGINT NOT NULL DEFAULT 0, tokens BIGINT NOT NULL DEFAULT 0,
  PRIMARY KEY (scope, window_start) );
-- usage (ADD COLUMN IF NOT EXISTS, nullable): key_id, endpoint_id, route, target_kind, deployment_id, replica_id, node_id,
--   artifact_digest TEXT; queue_ms, ttft_ms, images, characters INT; audio_seconds REAL; cost_basis TEXT NOT NULL DEFAULT 'vendor_list'
-- usage_hourly: key_id, endpoint_id, deployment_id, cost_basis; prices: cost_basis (default 'vendor_list'); kills: scope check widened
```

`cap_`, `mdl_`, `inr_`, `ink_` are registered in `ObjectResolvers`. Quotas (spec decision 52) are declared at `init`.

## 2. Contracts

- **`serving`** (T1). `ModelHost` (every method but `kind`, `describe` and `observe` defaults to `Unsupported`):
  `kind()`; `capabilities() -> HostCaps { fit, benchmarks, swapping, store, runs, telemetry: Full | Mapped | None }`;
  `describe(cx, host) -> HostState { api_version, features, state, version, kb_revision, pending_reboot }`;
  `report(cx, host, probe) -> CapabilityReport`; `fit(cx, host, FitRequest) -> Vec<FitAnswer>`; `assign(cx, host,
  Assignment, key)`; `observe(cx, host) -> Vec<AssignmentObserved>`; `load|unload|drain|unassign(cx, host, id, key)`;
  `fetch(cx, host, StoreFetch { digest, size, mirror }, key) -> TaskState`; `evict|pin(cx, host, digest)`;
  `store(cx, host) -> StoreState`; `bench(cx, host, BenchRequest, key)`; `benchmarks(cx, host, since)`; `run(cx, host,
  RunRequest { kind: Prepare | Maintain | Retune, policy }, key) -> RunState`; `approve(cx, host, run, step, decision)`;
  `dial(cx, host, replica) -> DataPath::{ Local(path), Direct(addr), Link(node), Cluster(target, service) }`.
  `HostRef { target, server, cluster }`. Types follow spec decisions 13–15: `CapabilityReport` (with reserved
  `attestation`, `reliability`, `owner_ref`), `FitRequest`, `FitAnswer { fits: Yes | WithEviction(ids) | No(reason),
  engine, artifact, memory, estimate { tokens_per_s: (low, high), ttft_ms, load_seconds, evidence }, needs }`,
  `Assignment`, `AssignmentState`, `BenchmarkResult`, `LoadSample`. Slot `ServingEvents` (filled by `inference`):
  `event(HostEvent)`, `load(Vec<LoadSample>)`, `approval(ApprovalNeeded)`. `conformance::run(factory)`: describe,
  report, fit determinism, assign idempotency, state order, load and unload, drain, store fetch and a corrupted blob.
- **Slots between the two plugins** (in `serving`). `FleetTargets`: `resolve(deployment) -> FleetTarget { wires,
  modalities, price_model }`; `pick(PickRequest { deployment, wire, modality, key, session, prefix_hash, exclude })
  -> Pick::{ Replica { id, path, slots }, Queue { position }, Cold { waking }, Unavailable }`; `report(Outcome {
  replica, status, queue_ms, ttft_ms, usage })`; `wake(deployment)`. An empty slot answers `Unavailable`.
  `GatewayAdmin`: `ensure_tenant(workspace)`, `put_key|rotate_key|revoke_key|list_keys`, `put_routes(endpoint,
  generation, routes)`, `delete_routes`, `put_fleet_price(model)`, `usage(query)`, `kill|unkill`. An empty slot
  answers `gateway_unavailable`.
- **`node-proto`** (advertised in `hello` as `fire`, `infer.relay`, `node.reboot`): tasks `fire.install { release_url,
  sha256, signature, flags_file }`, `fire.adopt { labels, policy }`, `fire.update`, `fire.uninstall { keep_models }`,
  `fire.detach`, `node.reboot { reason }`; commands `fire.status`, `fire.call { method, path, body, idempotency_key }`
  (allow-list: `fit`, `assignments`, `runs`, `benchmarks`, `store`, `machine:probe`), `fire.events { cursor }`,
  `infer.relay.apply { generation, listen, peers[], tunnel, mirror }`; frame `fire.load`; events `fire.<name>`.
- **`deploy`**: `TargetKind::InferenceFleet`; `Capabilities.accelerators: Vec<AcceleratorCap { class, count,
  memory_mib }>`, `.inference: Option<InferenceCap { api, modalities, wires }>` (absent by default).
- **`resources`**: `inference-deployment.schema.json`, `inference-endpoint.schema.json`; both kinds
  `scaling { autoscale: true, sleep: Allowed, pausable: true }` (the endpoint kind: all off).
- **`scaler`** (H38): `ScalerKind { id: "inference", self_binding: true, units: [load, queue_depth, tokens_in_flight,
  ttft_p95_ms] }`. **`deploy::scaling`**: `WakeRequest.reason` gains `Demand`.
- **Fakes:** `fire-fake` (spec decision 19); `serving-fake` (scripted hosts, fits, load times and faults).

## 3. Programs and consumers (H02)

| Name | Kind | Steps |
|---|---|---|
| `inference.node` | reconcile per node; group `node-lifecycle`, `Queue`; semaphores `checkup`, `approve`, `drain`, `cancel` | `prepare` → `install` or `adopt` → `prepare_machine` (waits: `waiting_approval`, `waiting_reboot` → drain → `Wait(Window)` → `node.reboot`) → `report` → `relay` (`infer.relay.apply`, path probe) → `bench` → `ready` → `wait`; on `disable`: `drain` → `detach` → (`uninstall`) |
| `inference.fire.rollout` | one per installation channel | waves 1, 10 %, rest: per node `drain` → `fire.update` → `describe` → `ready`; halt after 10 min |
| `inference.catalog.sync` | schedule daily; on demand | fetch bundle → verify → upsert `models`, `artifacts` → retire missing → invalidate fits |
| `inference.cache.ingest` | per digest; semaphore 2 per installation | resolve source and credential → ranged download → verify → `ready` |
| `inference.cache.gc` | schedule daily | installation cache, then each node's store (spec decision 29) |
| `inference.deployment` | reconcile per deployment; group `resource-lifecycle`, `Queue`; semaphores `checkup`, `wake`, `sleep`, `cancel` | `resolve` → `fits` → `place` → `commit` (replica rows, outbox, quota) → `distribute` → `assign` → `settle` → `wait` |
| `ServingEvents` sink | slot provider | event → replica or node state, outbox, `checkup`; `load` → upsert `load`; approval → row and H17 event |
| consumers | durable | `resources` (kind changed or deleted → program, routes through `GatewayAdmin`); `compute` (server lost, drain, link state); `autoscale` wake and sleep through the target adapter |

## 4. Agent, relay, telemetry, Kubernetes

- **Agent `fire`**: finds Fire by its service and `fire status --json`; keeps the admin token at
  `/var/lib/ever-one/fire/admin.token` (0600) and the data key beside it; bridges `/fire/v1/events` to `event`
  frames; scrapes `/fire/v1/metrics` every 30 s into H16 batches; reads `/fire/v1/telemetry?cursor=` (cursor on disk)
  for runs, benchmarks and counters; refuses any `fire.call` path outside the allow-list.
- **Agent `infer_relay`**: listeners `/run/ever-one/infer.sock`, `:7421` (mutual TLS, peers from `infer.relay.apply`)
  and the tunnel client to `/rt/inference/{node}`; per request: check the peer, add the Fire key, stream both ways,
  count in flight, log no body (the gateway has already set `model` to the replica's assignment id, as it strips the
  provider prefix). The mirror on `127.0.0.1:7422` serves `GET /<digest>` from One's cache route (ranged, node
  certificate).
- **Inference-only build** (phase 1): Cargo feature set without `runtime`, `edge`, `mesh`; a Windows service and a
  launchd daemon; state in `%ProgramData%\EverOne` and `/Library/Application Support/EverOne`.
- **H16 series** (closed catalogue, additive): `accel_utilization_pct`, `accel_memory_used_bytes`,
  `accel_temperature_celsius`, `accel_power_watts` (label `accelerator`); `inference_inflight`, `inference_queued`,
  `inference_tokens_in_rate`, `inference_tokens_out_rate`, `inference_ttft_ms{q}`, `inference_replicas_ready`,
  `inference_load_seconds` (labels `deployment`, `replica`); `model_cache_bytes{location}`.
- **Kubernetes** (`k8s-render`): `StatefulSet <name>-model` (`podManagementPolicy: Parallel`, `replicas` from
  `Scaling::desired`, `volumeClaimTemplates` `models`, init container `ever-one model-fetch`, the recipe's container,
  readiness on the recipe's health path), `Service <name>-model`, a NetworkPolicy admitting the cluster agent only.

## 5. Frontend (`packages/plugins/inference`)

Nav section `ai`: `Inference` (`EndpointList`, `DeploymentList`, `ModelCatalog` with `FitColumn`, `KeyList` and
`KeyDialog` (value shown once), `UsageView`, `Playground`) and `Inference nodes` (`FleetTable`, `NodePage`:
`HardwareCard`, `LoadedModels`, `BenchmarkTable`, `RunJournal`, `ApprovalBanner`, `AddNodeDialog`). `resourceTabs`:
`replicas` (with `WhyThisNode`), `routes`; H38's `scaling` tab accepts the deployment kind. Live on
`inference:<workspace>`.

## 6. Tests

- **Unit:** `place` against a brute-force reference (`proptest`); the picker's distribution and affinity; token
  buckets and reservations on a fake clock; state machines of node, replica and hold; the engine-name scan.
- **Integration (real Postgres; `fire-fake`, `serving-fake`, `FakeProvider` of spec 017):** scenarios 1–8; crash
  injection at every step of the three reconcile programs; licence, allow-list, quota and policy refusals.
- **Conformance:** the `serving` kit on the three providers; `fire-conformance` on `fire-fake` and, nightly, on a
  real `fire` binary (CPU-only); `compute-conformance` S1, S3, S4 for `inference-fleet`; spec 017's suite unchanged.
- **End to end:** `node-sandbox` with `fire-fake` as the node's Fire (three nodes, one behind NAT); three One
  replicas for the `link` path; `kube-sandbox` with a fake accelerator resource; `airgap-sandbox`; console flows
  (add node → approve → deploy → key → playground; axe and keyboard). **Load:** `ever-one loadtest inference`.

## 7. Phases (four groups and spec 017 v1)

1. **A. Node contract**: contracts, `fire-fake`, conformance; the role on Linux; fleet view, telemetry, desktop agents
   (A-H46-1…7, 23).
2. **B. Catalog and distribution**: catalog, licences; cache, node fetch, pre-pull, mirror, garbage collection
   (A-H46-8…10).
3. **C. Deployments, scheduling, autoscaling**: kinds, scheduler; replicas, swapping, drain; H38 integration and scale
   to zero (A-H46-11…15).
4. **Spec 017 v1**, then **D. Endpoints and routing**: keys, listener, limits, routes; endpoints, picker, queue,
   failover, burst (A-H46-16…21).
5. **Kubernetes, meters, console, docs**: `docs/platform/inference.md`, `docs/platform/inference-nodes.md`, the gateway
   page (A-H46-22, 24, 25).
