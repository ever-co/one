# Plan H43: functions

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model

```sql
-- p_functions (One's database: control data only; no request, payload or log content)
CREATE TABLE p_functions.units (              -- mirror of the units of each resource's current release
  resource_id TEXT NOT NULL, name TEXT NOT NULL, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL,
  environment_id TEXT NOT NULL, ref_key TEXT NOT NULL DEFAULT '', release_id TEXT NOT NULL,
  handlers TEXT[] NOT NULL, triggers JSONB NOT NULL DEFAULT '{}', limits JSONB NOT NULL DEFAULT '{}',
  quarantined_until_release TEXT, updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (resource_id, name)
);
CREATE TABLE p_functions.event_subscriptions (
  resource_id TEXT NOT NULL, unit TEXT NOT NULL, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL,
  scope TEXT NOT NULL CHECK (scope IN ('project','workspace')), event_types TEXT[] NOT NULL,
  PRIMARY KEY (resource_id, unit)
);
CREATE INDEX event_subscriptions_types ON p_functions.event_subscriptions USING gin (event_types);
CREATE TABLE p_functions.processes (          -- observed trust-domain processes, from node event functions.state
  target_id TEXT NOT NULL, node_id TEXT NOT NULL, domain TEXT NOT NULL,   -- sha256(workspace/project/environment/ref[/resource])
  workspace_id TEXT NOT NULL, environment_id TEXT NOT NULL, ref_key TEXT NOT NULL DEFAULT '',
  generation BIGINT NOT NULL, runtime TEXT NOT NULL, runtime_version TEXT NOT NULL, isolation TEXT NOT NULL,
  units INT NOT NULL, status TEXT NOT NULL CHECK (status IN ('starting','serving','draining','degraded','stopped')),
  restarts INT NOT NULL DEFAULT 0, started_at TIMESTAMPTZ, seen_at TIMESTAMPTZ NOT NULL,
  PRIMARY KEY (target_id, node_id, domain)
);
CREATE TABLE p_functions.schedule_owners (
  resource_id TEXT NOT NULL, unit TEXT NOT NULL, target_id TEXT NOT NULL, node_id TEXT NOT NULL,
  assigned_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (resource_id, unit, target_id)
);
CREATE TABLE p_functions.invocations (        -- event, scheduled, background and manual invocations only
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, resource_id TEXT NOT NULL, unit TEXT NOT NULL,
  handler TEXT NOT NULL, trigger TEXT NOT NULL CHECK (trigger IN ('queue','schedule','event','background','email','workflow','manual')),
  status TEXT NOT NULL CHECK (status IN ('running','succeeded','failed','retrying','dead','missed')),
  attempt INT NOT NULL DEFAULT 1, release_id TEXT, node_id TEXT, started_at TIMESTAMPTZ NOT NULL, ended_at TIMESTAMPTZ,
  wall_ms INT, cpu_ms INT, error_name TEXT
);
CREATE INDEX invocations_resource ON p_functions.invocations (resource_id, started_at DESC);
CREATE TABLE p_functions.strikes (resource_id TEXT, unit TEXT, node_id TEXT, kind TEXT, at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_functions.usage_minutes (
  node_id TEXT NOT NULL, resource_id TEXT NOT NULL, unit TEXT NOT NULL, window_start TIMESTAMPTZ NOT NULL, seq INT NOT NULL,
  release_id TEXT, target_id TEXT, requests BIGINT NOT NULL, event_invocations BIGINT NOT NULL, errors BIGINT NOT NULL,
  cpu_ms BIGINT NOT NULL, wall_ms BIGINT NOT NULL, subrequests BIGINT NOT NULL, cpu_source TEXT NOT NULL,
  PRIMARY KEY (node_id, resource_id, unit, window_start, seq)
);
CREATE TABLE p_functions.usage_hours (        -- roll-up; emitted_at marks the H24 usage events as sent
  resource_id TEXT NOT NULL, hour TIMESTAMPTZ NOT NULL, meter TEXT NOT NULL, detail TEXT NOT NULL,
  quantity BIGINT NOT NULL, managed BOOLEAN NOT NULL, emitted_at TIMESTAMPTZ, PRIMARY KEY (resource_id, hour, meter, detail)
);
CREATE TABLE p_functions.limits (             -- installation row (workspace_id = '') and workspace overrides by staff
  workspace_id TEXT PRIMARY KEY, limits JSONB NOT NULL, updated_by TEXT, updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
```

Ids: `inv_<ULID>` registered in `ObjectResolvers`. Retention: invocations 7 days and 100,000 per resource; usage
minutes 7 days; strikes 24 h.

## 2. Contracts

```rust
// crates/contracts/functions (T1)
pub trait FunctionRuntime: Send + Sync {
    fn id(&self) -> &'static str;                                   // "workerd" | "node" | "fake"
    fn capabilities(&self, facts: &RuntimeFacts) -> FunctionCapabilities;
    fn render(&self, domain: &DomainState, paths: &DomainPaths) -> Result<RenderedConfig, RuntimeError>;
    fn argv(&self, rendered: &RenderedConfig, listeners: &[ListenerSpec]) -> Vec<String>;
    async fn check(&self, unit: &UnitState, paths: &DomainPaths, budget: Duration) -> Result<CheckReport, RuntimeError>;
    async fn health(&self, internal: &Endpoint) -> Health;
    fn parse_usage(&self, record: &[u8]) -> Option<InvocationUsage>;
}
pub enum ListenerSpec { Addr { name: ListenerName, addr: SocketAddr }, Unix { name: ListenerName, path: PathBuf },
                        Fd { name: ListenerName, fd: RawFd } }
#[async_trait] pub trait Invocations: Send + Sync {                // node side; client of the internal socket
    async fn invoke(&self, req: InvocationRequest) -> Result<InvocationOutcome, InvokeError>;
}
```

- `DomainState { key, generation, units: Vec<UnitState>, route_table, process_limits }`; `UnitState { resource_id, name,
  release_id, bundle_digest, entry, handlers, compatibility_date, flags, env: Vec<EnvEntry> (Plain | SecretFile),
  bindings: Vec<ResolvedBinding>, egress, limits, triggers, schedule_owner }`; `CheckReport { handlers, startup_cpu_ms,
  error }`; `InvocationRequest { resource_id, unit, handler, invocation_id, attempt, deadline, payload }`;
  `InvocationOutcome { outcome: Ok | Error { name, message }, acks, retries, usage }`; `Limits` (every row of spec
  decision 24, with `effective(installation, plan, unit)`); `FunctionBundle` (`function.json` types and a verifier).
- **Conformance** (`conformance::run(driver, sandbox)`): load and fetch; streaming response; plain and secret
  variables; a binding wrapper call against H44's fake gateway; internal invocation of each handler; each limit;
  usage record; generation swap under load; check mode on a throwing module. Capabilities gate the scenarios.
- **The fake driver** runs "bundles" that are JSON scripts (`respond`, `burn_cpu_ms`, `allocate_mib`, `throw`,
  `subrequest`, `call_binding`, `sleep_ms`) on a simulated clock, with settable capability flags, so both enforcement
  paths of spec decision 25 are tested without a real runtime.
- `crates/contracts/deploy`: `FunctionUnit`, `Workload.functions`, `Route.function`; capability `functions { runtimes[],
  per_request_cpu_time, per_isolate_cpu_limit, per_isolate_memory_limit, subrequest_limit, compat_min, compat_max }`.
- `crates/contracts/node-proto`: `apply.functions[]`; `functions.invoke`, `functions.probe`; events `functions.state`
  (process and per-unit readiness, check reports), `functions.invocation`, `functions.usage`.
- `crates/contracts/billing`: `Meter::FunctionRequests`, `Meter::FunctionCpuMs`. H11's strategy enum gains `function`.

## 3. Programs and consumers (H02)

| Name | Kind | Steps |
|---|---|---|
| `deployments.rollout` (H03, H10; unchanged) | program per deployment | for a `function` resource: `plan` = a diff per unit; `apply` = the node state with `functions[]`; ready = the unit's release serves in the current generation and its check passed; a failed check fails the deployment |
| `functions.on_release` | consumer of release pointer events | refresh `units` and `event_subscriptions`; write queue triggers through `Queues::set_trigger_consumer`; ensure system queues `_events`, `_background` through `Queues::ensure_system_queue` |
| `functions.events` | durable consumer of catalogued events | match subscriptions (project or workspace scope; skip own-invocation events) → `Queues::send` to `_events` with dedupe key `<event id>:<resource>` |
| `functions.schedule_owner` | reconcile helper per resource with schedules | choose one ready placement per target; move on `node.unreachable` after 60 s |
| `functions.on_state` | consumer of `functions.state` | upsert `processes`; conditions `ProcessDegraded`, `CheckFailed` |
| `functions.on_invocation` | consumer of `functions.invocation` | upsert `invocations`; record strikes; at three in ten minutes set `quarantined_until_release` and bump the resource's generation |
| `functions.on_usage` + `functions.usage_roll` | consumer; schedule hourly | upsert `usage_minutes`; roll into `usage_hours`; emit usage events once (`emitted_at`); `managed` decides whether the event is priced |
| `functions.probe` | program per node, on enrolment and on a runtime image change | pull image → `functions.probe` → write the capability key |
| `functions.prune` | schedule daily | invocations, usage minutes, strikes |

## 4. Runtime and agent changes

- **Agent module `functions`** (`crates/runner-agent`, using `crates/function-runtime`): `domains` (groups the
  applied units by trust-domain key; a process per domain, or per resource with `process_scope: resource` or a
  quarantine); `bundles` (pull by digest with H11's grant, verify signature and `function.json`, unpack read-only,
  prune by keep set); `secrets` (H09 lease into `/run/ever/fn/<domain8>/g<N>/secrets/`, mode 0400); `generation`
  (render → check changed units → start container `ever-fn-<domain8>-g<N>` through the engine provider with the
  placement's isolation level → health → edge upstream switch through the agent's `edge` module → drain → stop;
  500 ms coalescing; one swap at a time per domain); `invoker` (the `Invocations` client over
  `/run/ever/fn/<domain8>/internal.sock`, a stable path linked to the serving generation; also mounted into H44's
  gateway); `cron` (H19's evaluator; fires only when `schedule_owner`); `watchdog` (decision 25); `usage` (reads
  collector records from a local socket; per-minute windows; apportioning from cgroup `cpu.stat`); `probe`.
- **Driver `workerd`:** the rendered file declares one service per unit (modules embedded from the bundle directory,
  compatibility date and flags, text bindings, secrets from files, wrapper modules with inner credentials, service
  references, outbound = `guard`), the services `router`, `internal`, `guard`, `collector`, a network service limited
  to public addresses, and an external service for the gateway socket; sockets `public` → `router`, `internal` →
  `internal`. `internal` reaches a unit through its named entrypoint `__ever_internal`. Check mode loads one unit
  alone and exits.
- **Driver `node`:** a shim (`/opt/ever/shim.mjs` in the image) that imports the generated entry module, serves the
  public and internal listeners, and implements `env` with the same wrappers over the gateway socket; one container
  per function resource; limits by cgroup only (`per_isolate_*` false).
- **Platform modules** (JavaScript, in `crates/function-runtime/modules`, shipped in the image, unit-tested in the
  runtime): `router.js` (route table as an inner binding; header `ever-function`; in-flight counters; duration
  timeout; background enqueue through the queue wrapper), `internal.js`, `guard.js` (host and address-class checks;
  subrequest rate; hand-off to H45's proxy address when configured), `collector.js` (batched records to the agent),
  `wrappers/<kind>.js` (H44 handle interfaces).
- **`target-node`:** maps `Workload.functions[]` into `apply.functions[]`, `Route.function` into edge routes with the
  header rule, plan and observe per unit, capability `functions` from agent facts. **`kubernetes` + `k8s-render`:**
  spec decision 33; observe from Deployment status and the in-cluster agent's `functions.state`.
- **Build (H11):** strategy `function` in `builds`; the builder image gains `esbuild` and the pinned runtime binary for
  check mode; output = bundle tar + `function.json` pushed as an OCI artefact through `ImageRegistry`; fingerprint
  inputs add the entries and the compatibility date.
- **Image:** `one-function-runtime` built in-cluster from the pinned upstream release for `amd64` and `arm64`, with the
  modules and the shim; its digest is the plugin default.

## 5. Frontend (`packages/plugins/functions`)

Functions list (live on `functions:<workspace>`); function page tabs Overview, Invocations (filters by handler,
trigger and status; retry; manual invoke with a JSON editor), Limits and usage (effective limits with their source;
requests and CPU ms per day; `measured` or `apportioned`), Runtime (process, generation, node, isolation level,
restart for `functions:manage`); operator page Settings → Function limits; a "function" option in H25's new-resource
flow. Every page shows the CLI equivalent.

## 6. Tests

Unit: trust-domain keying and grouping (property test: no two workspaces, projects or refs share a key), limit
resolution, bundle manifest verification, route table, usage apportioning (sums to the process total), cron owner
choice, configuration rendering goldens (no secret in output). Driver conformance on `fake`, `workerd` and `node`
(node sandbox). Integration on real Postgres with the fake target and fake driver: rollout of a function, failed
check, quarantine after three strikes, event subscriptions to queue sends (H44 fake engine), usage roll-up idempotency,
planted-secret scans. Node sandbox: generation swap under load (200 requests/s, 50 swaps), 200 functions in one
process, link partition (schedules, queues, usage buffer), two workspaces at `sandboxed`. Cluster sandbox: spec
A-H43-15. E2E: push → build → deploy → request → queue message → scheduled run, with H44; console pages with axe and
keyboard checks.

## 7. Phases

1. Contract, kind, workload fields, manifest block, fake driver, rollout on the fake target (A-H43-1, 2 on `fake`).
2. Driver `workerd`, platform modules, the image, the probe (A-H43-2, 16).
3. Agent module: domains, bundles, secrets, generations, listeners, edge wiring, offline behaviour (A-H43-4, 5, 6, 8, 19).
4. Build strategy and artefact with H11 (A-H43-3).
5. Isolation mapping, limits on both paths, watchdog, quarantine, egress guard (A-H43-7, 9, 10).
6. Internal protocol, queue triggers, schedules, platform events, background invocations, records (A-H43-11–14).
7. Kubernetes mapping (A-H43-15). 8. Logs, series, usage, meters, quotas (A-H43-17, 18).
9. Driver `node`; surfaces, console, docs (A-H43-2 on `node`, A-H43-20).
10. Later phase: kind `component` (A-H43-21).
