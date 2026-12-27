# Plan H51: platform for platforms

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model

```sql
-- p_dispatch (new). The namespace's own settings live in p_resources (schema dispatch-namespace.schema.json).
CREATE TABLE p_dispatch.tenants (
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, namespace_id TEXT NOT NULL,          -- namespace_id = resource id
  external_id TEXT NOT NULL, plan TEXT, status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active','suspended','deleting')),
  isolation TEXT, limits JSONB, variables JSONB NOT NULL DEFAULT '{}', bindings JSONB NOT NULL DEFAULT '[]',
  tags TEXT[] NOT NULL DEFAULT '{}', metadata JSONB, links JSONB, quarantined_until TIMESTAMPTZ,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (namespace_id, external_id)
);
CREATE TABLE p_dispatch.scripts (
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, namespace_id TEXT NOT NULL, tenant_id TEXT NOT NULL REFERENCES p_dispatch.tenants(id),
  name TEXT NOT NULL, tags TEXT[] NOT NULL DEFAULT '{}', metadata JSONB, triggers JSONB, limits JSONB, variables JSONB,
  current_version_id TEXT, etag BIGINT NOT NULL DEFAULT 1, updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (namespace_id, name)
);
CREATE INDEX scripts_tenant ON p_dispatch.scripts (namespace_id, tenant_id);
CREATE INDEX scripts_tags ON p_dispatch.scripts USING gin (tags);
CREATE INDEX scripts_prefix ON p_dispatch.scripts (namespace_id, name text_pattern_ops);
CREATE TABLE p_dispatch.script_versions (
  id TEXT PRIMARY KEY, script_id TEXT NOT NULL REFERENCES p_dispatch.scripts(id) ON DELETE CASCADE, digest TEXT NOT NULL,
  size_bytes BIGINT NOT NULL, handlers JSONB, compatibility_date DATE NOT NULL, flags JSONB, check_result JSONB,
  uploaded_by TEXT NOT NULL, message TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE p_dispatch.secrets (namespace_id TEXT, tenant_id TEXT DEFAULT '', script_id TEXT DEFAULT '', name TEXT,
  secret_ref JSONB NOT NULL, PRIMARY KEY (namespace_id, tenant_id, script_id, name));   -- values in SecretsBackend
CREATE TABLE p_dispatch.schedules (script_id TEXT REFERENCES p_dispatch.scripts(id) ON DELETE CASCADE, idx INT,
  namespace_id TEXT NOT NULL, cron TEXT NOT NULL, timezone TEXT NOT NULL, PRIMARY KEY (script_id, idx));
CREATE TABLE p_dispatch.hosts (                       -- awake tenant hosts (modes process and vm) and shared shards
  namespace_id TEXT, tenant_id TEXT DEFAULT '', target_id TEXT, node_id TEXT, mode TEXT NOT NULL, handle TEXT,
  status TEXT NOT NULL, generation BIGINT, started_at TIMESTAMPTZ, last_request_at TIMESTAMPTZ,
  PRIMARY KEY (namespace_id, tenant_id, target_id, node_id)
);
CREATE TABLE p_dispatch.usage_hourly (
  namespace_id TEXT, tenant_id TEXT, script_id TEXT, region TEXT DEFAULT '', hour TIMESTAMPTZ,
  requests BIGINT, event_invocations BIGINT, errors BIGINT, cpu_ms BIGINT, wall_ms BIGINT, subrequests BIGINT,
  cold_starts BIGINT, limit_hits JSONB, primitive_ops BIGINT, egress_bytes BIGINT,
  PRIMARY KEY (namespace_id, tenant_id, script_id, region, hour)
) PARTITION BY RANGE (hour);                          -- monthly partitions; 400 days kept
CREATE TABLE p_dispatch.usage_seen (node_id TEXT, namespace_id TEXT, window_start TIMESTAMPTZ, seq BIGINT,
  PRIMARY KEY (node_id, namespace_id, window_start, seq));                               -- idempotency, 48 h
```

Bundles are OCI artefacts in H11's registry under the namespace's repository; a version's digest is in the
namespace's keep set (`Releases::keep_set`, H01) while the version exists. Log tokens are stateless (HMAC with a
per-namespace key held in `SecretsBackend`; rotating the key revokes them).

## 2. Contracts

- **`crates/contracts/dispatch`** (T1): `NamespaceSpec`, `Dispatcher::{Builtin(Rules), Function { resource, unit }}`,
  `Outbound::{Policy(EgressPolicyRef), Function { resource, unit, on_error }}`, `Isolation::{Shared, Process, Vm}`,
  `TenantLimits` and `limits::effective(layers) -> TenantLimits` (pure), `routing::resolve(&Rules, &RequestParts) ->
  Option<ScriptName>` (pure; shared by One, the module and `ever-one dev`), `ScriptRef { name, digest, tenant, plan,
  limits, env_refs, triggers }`, `DispatchUsageWindow`, the log-token codec, slot `TenantUsage::record(source,
  window)` (H44's gateway and H45's proxy report tenant-labelled counters through the agent).
- **Contract `tenant-host`** (same crate): `trait TenantHost { fn id(); fn capabilities() -> HostCaps; async fn
  ensure(&self, cx, HostSpec { namespace, tenant, level, limits, runtime_image, generation }) -> HostEndpoint; async fn
  stop(&self, cx, handle); async fn status(&self, cx, handle) -> HostStatus; }`, slot `TenantHosts`. Providers:
  `tenant-host-process` (a platform container per tenant through H05's engine provider, H43's supervision),
  `tenant-host-machine` (an H58 machine from the runtime image, resumed from a warm snapshot),
  `tenant-host-fake` (scripted start times, crashes and capacity).
- **`crates/dispatch-conformance`** (T6): scenarios × runtime driver × host provider: dispatch by each rule, errors,
  header stripping, key check, each limit, both loading paths, outbound policy and function, env isolation, cold-start
  budgets, usage sums.
- **H43's driver seam** (additive): `FunctionCapabilities.dynamic_load: bool` (default false);
  `RenderInput.namespaces[]` (router configuration, shard, units of the generation); the `fake` driver implements
  both loading paths and every limit result, so the plugin is testable without the real runtime.
- **`crates/contracts/deploy`** (additive, omitted from canonical JSON when empty): `Workload.namespaces[]:
  NamespaceWorkload { resource, isolation, dispatcher, outbound, defaults, plans, caps, shards }`, `Route.namespace`;
  capability key `dispatch { dynamic_load, hosts[] }`.
- **`crates/contracts/node-proto`** (additive, advertised in `hello`): `apply.namespaces[]`; commands
  `dispatch.invalidate { namespace, names[] | tenant | all }`, `dispatch.check { namespace, digest }`,
  `dispatch.host { ensure | stop }`; request `dispatch.lookup { namespace, name } -> ScriptRef | NotFound`; events
  `dispatch.usage`, `dispatch.state`.
- **`crates/contracts/bindings`** (additive): binding kind `dispatch` (target kind `dispatch-namespace`, access
  `call`); option templates `{tenant}`, `{script}`; prefix quotas; push consumer target `Dispatch { namespace, script }`.
- **Uses:** `Registry` (H11), `SecretsBackend` and `ConfigResolver` (H09), `EgressPolicies` (H45), `Invocations` and
  `FunctionRuntime` (H43), `Datapoints` (H44), `Hostnames` read side (H47), `Machines` (H58), `Scaling` holds and the
  activator (H38), `Quotas` (H24), `LogStore` (H16), `Jurisdictions` (H56). Without H45 only mode `function` and the
  guard apply; without H58 mode `vm` is refused; without `datapoints` usage is served from the rollups only.

## 3. Programs and consumers (H02)

| Name | Kind | Steps |
|---|---|---|
| `dispatch.check` | program per uploaded version (10 s deadline) | pick a node of the namespace → `dispatch.check` → store handlers or the error → set `current_version` on success |
| `dispatch.bulk` | program per bulk call | per script: assemble, store, check; outcomes in the operation result |
| `dispatch.fanout` | consumer of `dispatch.script_changed`, `tenant_changed`, `namespace_changed` (outbox) | coalesce 200 ms → `dispatch.invalidate` to the namespace's nodes; schedule table to the schedule owner |
| `dispatch.on_usage` | consumer of node event `dispatch.usage` | dedupe (`usage_seen`) → upsert `usage_hourly` → write data points to `_tenant_usage` |
| `dispatch.usage_close` | schedule 00:10 UTC | close the previous day per namespace → `dispatch.usage_closed` |
| `dispatch.hosts` | schedule every minute | awake hosts against quota and idle time; quarantine moves; stop strays |
| `dispatch.export_tenant` / `dispatch.purge_tenant` | programs per tenant | archive (spec 019) → delete scripts, versions, secrets → prefix deletes through H44's admin path → report |
| `dispatch.gc` | schedule daily | versions beyond 10, keep-set updates, expired partitions, `usage_seen` |

Billing: the agent derives H43's `functions.usage` window of the namespace resource (unit `_namespace`) and the
`dispatch.usage` windows from the same counters with the same `seq`, so the per-tenant sums equal what `functions`
hands to H24 (A-H51-16).

## 4. Runtime and agent

- **`tenant-router`** (platform module in every namespace process): the dispatch listener (key check per
  generation), the lookup cache (asks the agent, which asks One on a miss), effective limits per call, token buckets
  and concurrency per tenant, deficit round-robin admission, the CPU-share throttle, the loader, counters per tenant
  and script per minute. Loading path A (`dynamic_load`): load on first call, unload after `idle_unload` or by memory
  pressure, least recently used first. Path B: the module holds the request and asks the agent for the script; the
  agent renders the shard's next generation with it (coalesced 500 ms, H43 decision 22) and the old generation
  forwards the held request to the new one.
- **`dispatcher`**: the built-in rules (`routing::resolve`) on the namespace's public listener; a request that
  arrives at a shard that does not own the tenant is forwarded once to the owning shard.
- **`outbound`**: receives every outbound call from the guard. Mode `policy`: hands the connection to H45's proxy
  with the tenant as subject over the module's authenticated local hop. Mode `function`: sends the request as data to
  the vendor's outbound unit through that unit's process (the second cross-domain hop), with `ctx.dispatch`; applies
  `on_error`; marks its own calls so they do not re-enter.
- **Binding wrapper `dispatch`** (in the vendor's process): `get`, `resolve`, typed errors, the per-generation key in
  an inner binding tenant code and vendor code cannot read.
- **Agent module `dispatch`** (`crates/runner-agent`): shards per namespace (`ceil(units / 400)`, 1–8 processes),
  tenant → shard by consistent hash, the lookup cache (100,000 entries), bundle cache (H43's directory), key
  distribution to bound dispatcher processes, tenant hosts through `dispatch.host`, the schedule owner, usage windows
  (buffered 24 h or 64 MiB like H43's).
- **Kubernetes:** `crates/k8s-render` adds Deployments `ever-ns-<ns8>-<shard>` and `ever-nst-<ns8>-<tenant8>`,
  Services, the NetworkPolicy that admits the dispatch port only from bound dispatcher pods and the in-cluster agent,
  and the RuntimeClass of the level.

## 5. Frontend

`packages/plugins/dispatch`: the Platform area (spec decision 38) with live counters on topic
`dispatch:<workspace>`, the tenant page with a log tail, the dispatch test tool, the outbound policy editor, limits
and plans, usage tables with export. `packages/sdk/one-sdk`: generated `dispatch` client plus the three helpers.
`packages/sdk/one-bindings`: `DispatchNamespace`, errors, `OutboundContext`. Docs: "Build a platform on One" with a
complete TypeScript example (upload, dispatcher, outbound function, usage query, log stream).

## 6. Tests

- **Unit:** `limits::effective` layering (property test: a lower layer never exceeds `caps.limits`); routing rules;
  token codec; bundle assembly (size, traversal, duplicate paths); deficit round-robin fairness on synthetic loads.
- **Integration on real Postgres** with the `fake` driver, `tenant-host-fake`, fakes for edge, hostnames, registry,
  datapoints and egress: every scenario of spec §2; crash injection in `dispatch.check`, `bulk`, `purge_tenant`;
  usage idempotency with replayed and reordered windows; quota refusals.
- **Conformance:** `dispatch-conformance` on `fake` (every change) and on `workerd` and `node` with hosts `process` and
  `machine` (nightly on `node-sandbox`).
- **Security suites (real runtime, nightly):** *exfiltration* — tenant code tries `env` enumeration, error and stack
  inspection, timing of a non-allowed host, DNS for a denied name, a placeholder in a body or another header, a
  redirect from the allowed host, a request to the metadata range, reading `params`; each must fail with the
  planted secret absent from all captures. *Cross-tenant* — header spoofing, calling another script by name, reading
  another tenant's prefix, a forged dispatch key.
- **Load (real runtime):** noisy neighbour (A-H51-10); 100,000 scripts and 2,000 awake tenants (A-H51-21).
- **Kubernetes:** golden manifests and one run on `kube-sandbox`. **e2e (console):** upload → test tool → live logs.

## 7. Phases

- **A. Objects and upload:** plugin, tenants, scripts, versions, registry, check, bulk, quotas (A-H51-1–4, 20).
- **B. Dispatch:** binding, both dispatchers, the listener, lookup and invalidation, both loading paths, schedules
  and queues (A-H51-5–8, 15).
- **C. Limits and outbound:** limits table, fair use, quarantine, policy and function modes, secrets (A-H51-9–12).
- **D. Isolation and targets:** `tenant-host` providers, levels, Kubernetes, single node (A-H51-13, 14, 19).
- **E. Usage, logs, surfaces:** usage windows, rollups, dataset, log streams and tokens, export and purge, SDKs,
  console, docs (A-H51-16–18, 21, 22).
