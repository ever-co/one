# Plan H38: autoscaling and scale to zero

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model

```sql
-- p_autoscale
CREATE TABLE p_autoscale.state (                         -- one row per process that has a policy
  resource_id TEXT NOT NULL, process TEXT NOT NULL, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL,
  environment_id TEXT NOT NULL, target_id TEXT, release_id TEXT, policy JSONB NOT NULL,
  desired INT NOT NULL, ready INT NOT NULL DEFAULT 0,
  mode TEXT NOT NULL DEFAULT 'auto' CHECK (mode IN ('auto','override','paused')),
  override_replicas INT, override_until TIMESTAMPTZ, mode_by TEXT, mode_at TIMESTAMPTZ,
  phase TEXT NOT NULL DEFAULT 'active' CHECK (phase IN ('active','armed','asleep','waking','frozen','limited','env_paused')),
  asleep_since TIMESTAMPTZ, home_node TEXT, snapshot_valid BOOLEAN NOT NULL DEFAULT false,
  recommendations JSONB NOT NULL DEFAULT '[]',           -- ≤ 240 [at, raw] pairs: the two stabilisation windows
  last_out_at TIMESTAMPTZ, last_in_at TIMESTAMPTZ, period_start TIMESTAMPTZ, period_moved INT NOT NULL DEFAULT 0,
  stale_since TIMESTAMPTZ, conditions JSONB NOT NULL DEFAULT '[]', updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (resource_id, process)
);                                                       -- index on (environment_id)
CREATE UNLOGGED TABLE p_autoscale.samples (              -- last 12 samples per source; refilled within 60 s after a crash
  resource_id TEXT NOT NULL, process TEXT NOT NULL, source TEXT NOT NULL,   -- a node id, or scl_… for a scaler
  ring JSONB NOT NULL, updated_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (resource_id, process, source)
);
CREATE TABLE p_autoscale.events (                        -- sce_…; kept 90 days
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT NOT NULL,
  resource_id TEXT, process TEXT, kind TEXT NOT NULL CHECK (kind IN ('scale','sleep','wake','wake_failed','override',
    'pause','resume','limited','env_pause','env_resume')), from_replicas INT, to_replicas INT, trigger TEXT,
  reasons JSONB, wake JSONB, actor TEXT, at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX events_resource ON p_autoscale.events (resource_id, at DESC, id DESC);   -- plus (workspace_id, at) for usage
CREATE TABLE p_autoscale.scalers (                       -- scl_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT, name TEXT NOT NULL,
  kind TEXT NOT NULL, config JSONB NOT NULL, auth_ref TEXT, vantage TEXT NOT NULL DEFAULT 'one' CHECK (vantage IN ('one','target')),
  interval_seconds INT NOT NULL DEFAULT 30, status TEXT NOT NULL DEFAULT 'unknown', last_value DOUBLE PRECISION,
  last_read_at TIMESTAMPTZ, last_error TEXT, failures INT NOT NULL DEFAULT 0, created_by TEXT,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX scalers_name ON p_autoscale.scalers (project_id, coalesce(environment_id, ''), name) WHERE deleted_at IS NULL;
CREATE TABLE p_autoscale.holds (                         -- hld_…
  id TEXT PRIMARY KEY, subject_kind TEXT NOT NULL CHECK (subject_kind IN ('resource','environment')), subject_id TEXT NOT NULL,
  reason TEXT NOT NULL, holder TEXT NOT NULL, expires_at TIMESTAMPTZ NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);                                                       -- index on (subject_kind, subject_id, expires_at)
CREATE TABLE p_autoscale.schedules (
  environment_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL,
  active_hours JSONB /* { start, stop, timezone } */, auto_pause_idle_hours INT,
  on_request TEXT NOT NULL DEFAULT 'resume' CHECK (on_request IN ('resume','page')), exclude TEXT[] NOT NULL DEFAULT '{}',
  allow_protected BOOLEAN NOT NULL DEFAULT false, updated_by TEXT, updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE p_autoscale.environments (
  environment_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'active'
    CHECK (state IN ('active','pausing','paused','resuming')), reason TEXT, since TIMESTAMPTZ, resumes_at TIMESTAMPTZ,
  keep_awake_until TIMESTAMPTZ, last_activity_at TIMESTAMPTZ NOT NULL DEFAULT now()   -- written at most once per 5 min
);
-- expand migrations in other plugins' sets, owned by this spec
ALTER TABLE p_resources.environments ADD COLUMN IF NOT EXISTS state TEXT NOT NULL DEFAULT 'active',
  ADD COLUMN IF NOT EXISTS state_reason TEXT, ADD COLUMN IF NOT EXISTS state_until TIMESTAMPTZ;        -- phase 8
-- phase 5: p_compute.pools.asleep_reserve_pct INT NOT NULL DEFAULT 0; p_compute.assignments.asleep BOOLEAN NOT NULL DEFAULT false
```

`autoscale.usage` is computed from `events` (sleep and wake pairs per resource and day). `scl_` is registered in
`ObjectResolvers`. The quotas of spec decision 36 are declared at `init`; without `billing` they are config defaults.

## 2. Contracts

- **`deploy::workload`** (every new field `#[serde(default, skip_serializing_if = …)]`, default-valued sub-fields
  skipped, so existing hashes hold): `Process.autoscale: Option<Autoscale { min, max, targets: Vec<ScaleTarget>,
  cpu_target_pct, memory_target_pct, up: ScaleStep, down: ScaleStep, tolerance_pct, warmup_seconds, on_missing, idle:
  Option<Idle> }>`; `ScaleTarget { metric: Cpu|Memory|Rps|Inflight|Latency|External, value: u32, percentile, scaler,
  activation }`; `Idle { after_seconds, action: Stop|Suspend, streams: KeepAwake|Ignore, wake_on: Vec<Http|Tcp|
  Internal> }`; `Port.concurrency: Option<Concurrency { kind, soft, hard, queue_ms }>`; `Route.wake: Option<RouteWake {
  hold_seconds, max_held, crawlers, no_wake_paths, starting_page }>`. `Workload::problems` gains the static rules:
  `min ≤ max`, ≤ 6 targets, one per metric except `external`, `idle` only with `min 0`, request targets need a route.
- **`deploy::scaling`** (new; slots follow the `Releases` pattern: a struct with `install(provider)`): `Scaling`
  over `ScalingProvider { desired(resource, process) -> Option<u32>; acquire_hold(HoldRequest { subject, reason,
  holder, ttl }) -> HoldId; release_hold(id); pause_environment(env, reason, by); resume_environment(env, minutes,
  by) }` (an empty slot answers `None` and no-op holds); `ScaleSignals` over `SignalSink { samples(batch);
  instance_event(event); wake_request(request) -> WakeAnswer }`. Types: `ScaleSample { resource, process, node, at,
  ready, cpu_pct, memory_pct, rps, inflight, inflight_max, latency_ms { p50, p95, p99 }, errors_pct }` (every measure
  optional); `InstanceEvent::{Slept, Woke(WakeRecord), WakeFailed}`; `WakeRequest { subject, reason: Capacity|Paused }`.
- **`deploy::workload_target`**: `scale(cx, target, subject, ScaleRequest { process, replicas, reason }, key)`,
  `wake(cx, target, subject, process, key)`, `sleep(…)`, each defaulting to `Unsupported`; `Capabilities` gains
  `scale_signals: Vec<ScaleMetric>`, `scale_to_zero: bool`, `wake_protocols: Vec<WakeOn>`, `suspend_resume: bool`;
  `ProcessObserved.sleep: Option<SleepObserved { since, reason, home, snapshot }>`. Reported values: `node` and
  `node-pool` all five signals, `scale_to_zero` when the agent advertises `sleep`, `[http, tcp]` plus `internal` with
  `services.apply`; `kubernetes` `cpu`, `memory`, and with the activator the request signals, `scale_to_zero`,
  `[http]`; `fake` configurable; every other kind nothing.
- **`scaler`** (T1): `Scaler`, `ScalerKind { id, config_schema, vantages, unit }`, `ScalerCx { auth, dial }`,
  `ScalerBinding`, `ScalerReading`, `ScalerError::{Unreachable, Auth, Invalid, Unsupported}`, registry `Scalers`,
  `conformance::run(factory)` (reading, staleness, bad credentials, unreachable, no secret in any error).
- **`edge`**: `HttpRoute.wake: Option<WakeRoute { process, hold_ms, max_held, crawlers, no_wake_paths, starting_page,
  paused: Option<Paused { on_request, reason, resumes_at }> }>`, `HttpRoute.balance: Option<Balance { kind, hard,
  queue_ms }>`, `L4Route.wake`, `Upstream::Activator { endpoint }`, `EdgeState.activator`, const `CRAWLER_AGENTS`.
- **`node-proto`** (advertised in `hello` as `sleep`, `signals`, `scaler.read`, `suspend`): `apply.processes[].sleep
  { after_seconds, action, streams, wake_on }` (present only while armed) and `.ports[].concurrency`; commands
  `instance.wake`, `instance.sleep`, `scaler.read { kind, config, auth_ref }`; frames `signal`, `wake.request`; events
  `instance.slept|woke|wake_failed`; `services.apply` endpoint kind `activator`.
- **`resources`**: `Phase::Asleep` (`"asleep"`); environment DTO `state`, `state_reason`, `state_until`; provider
  method `set_environment_state` behind the `Resources` slot; `KindRegistration.scaling { autoscale, sleep:
  Allowed|OptIn|Never, pausable }` (default `true, Allowed, true`; `database` `false, OptIn, true`; `vm` all off).
- **Fakes:** `scaler-fake` (scripted series; faults: stale, bad credentials, unreachable); `workload-fake` gains
  `scale`, sleep, wake, start-time profiles and a snapshot runtime; `edge-fake` gains an activator and in-flight counts.

## 3. Programs and consumers (H02)

| Name | Kind | Steps |
|---|---|---|
| `autoscale.reconcile` | reconcile per resource with a policy; group `autoscale`, `Queue`; semaphores `checkup`, `wake`, `sleep`, `cancel` | `load` (policy of the current release; upsert `state`; no policy → end) → `gate` (mode, holds, environment state) → `read` (sample rings; due scalers through `Scaler::read` or `scaler.read`) → `decide` (pure, `decide.rs`) → `commit` (state, event row, outbox, `Quotas::reserve` or `release`) → `apply` (`scale`, `wake` or `sleep`) → `settle` (observe until ready = desired, ≤ 120 s; `Capacity` → `limited`) → `wait` |
| `autoscale.environment` | reconcile per environment with a schedule or a non-active state; group `environment-state`, `Queue`; semaphores `checkup`, `wake`, `cancel` | `plan` (next start or stop occurrence, idle deadline, `keep_awake_until`) → `wait` → `pausing` (wait out holds; reverse `depends_on`: phase `env_paused`, `scale` 0; H19 suspension; routes `paused`) → `paused` (`set_environment_state`) → `wait` → `resuming` (`depends_on` order, wait ready) → `active` |
| `ScaleSignals` sink | slot provider | `samples` → upsert ring → `could_change(state, rings)` → `signal(checkup)`; `instance_event` → phase, event row, outbox; `wake_request` → `signal(wake)` on the resource's or the environment's program |
| consumers | durable | `resources` events (changed → ensure program and `checkup`; deleted → purge state, release quota, end program); `deployments` events (environment activity) |
| schedules | — | `autoscale.holds_expire` every minute (delete expired holds → `checkup`); `autoscale.prune` daily (events older than 90 days) |

## 4. Edge and runtime

- **Activator** (`crates/runner-agent::activator`, started as `ever-one activator`; `hyper` for HTTP/1.1 and h2c,
  `tokio::io::copy_bidirectional` for TCP): listens on `/run/ever-one/activator.sock` (the local edge), `<mesh
  address>:7419` (other edge nodes; mesh peers only) and one TCP listener per sleeping L4 or VIP port (range
  20000–29999). It gets its table (`process → state, instance address, hard, hold, max_held, wake rules`) from the
  agent over `/run/ever-one/activator-ctl.sock`, calls `wake(process)` there, and reports `idle` and `active` edges
  and counters. On an update the agent passes the listening sockets on; the old process drains for ≤ 30 s.
- **Agent `sleeper`**: per armed instance `running → idle → stopping → asleep → waking → running`, persisted in
  `/var/lib/ever-one/sleeper.json` (a restarted agent keeps asleep instances asleep and re-arms timers). The drift
  reconciler (H04 decision 12) skips `asleep`. The admission check reads available memory minus the node reserve.
- **Agent `signals`**: CPU and memory from H16's `stats` ring, request fields from the edge access accounting (H06
  decision 3a) and the activator's counters. **Agent `scaler`**: runs `crates/scalers` clients for `scaler.read`.
- **`edge-caddy`**: `balance` → `selection_policy: least_conn`, `upstreams[].max_requests = hard`, `try_duration =
  queue_ms`, `try_interval` 100 ms; `Upstream::Activator` → `dial` the unix socket or mesh endpoint, set
  `X-Ever-Wake-Target`, delete client copies, no retry for non-idempotent methods; a `paused` route with `page` is a
  static response. Option names are confirmed against the pinned provider version at build time.
- **Kubernetes**: HPA `behavior.scaleUp { stabilizationWindowSeconds: up.window_seconds, selectPolicy: Max, policies:
  [Percent step_percent, Pods step_count] per period_seconds }`, `scaleDown` likewise (a zero `step_percent` omits the
  `Percent` policy); One-loop mode omits `replicas` and the HPA and patches `…/scale`. Objects: `Deployment` and
  `Service ever-one-activator` in `ever-one-system` (the same binary; its control peer is the cluster agent); per
  armed process `Service <resource>-<process>-wake` without a selector plus an `EndpointSlice` on the activator pods;
  the route's backend switches between the two Services; NetworkPolicy ingress from pods labelled
  `one.ever.co/component=activator`; RBAC `deployments/scale`, `statefulsets/scale`, `endpointslices`.
- **Pools** (`crates/scheduler`, `compute`): `NodeView` counts asleep assignments at `asleep_reserve_pct`;
  `PoolScheduler::rehome(assignment)` moves an asleep assignment without a start.

## 5. Frontend (`packages/plugins/autoscale`)

`resourceTabs` entry `scaling` (kinds `app`, `stack`, `service`, `zero-site`, `tenant-instance`, `database`) with
`PolicyEditor` (saves through `resources.update`; shows the `simulate` result first), `ReplicaGraph` (kit `TimeChart`),
`WakeHistory`, `ScalerList` and `ScalerDialog` (form from `config_schema`); `resourceActions` Wake, Sleep, Scale;
`ScheduleCard` in environment settings; `PausedBanner`. Live on `autoscale:<workspace>`.

## 6. Tests

- **Unit:** `decide` against a brute-force reference (`proptest`); the schedule state function on H19's vectors
  across daylight-saving changes; the `SpecCheck` matrix; the activator and `sleeper` state machines on a fake clock.
- **Integration (real Postgres;** `workload-fake`, `edge-fake`, `scaler-fake`, `metrics-fake`): spec scenarios 1–6;
  crash injection at every step of both programs (`ProgramHarness`); holds, overrides, quotas, missing metrics.
- **Conformance:** `compute-conformance` adds S1 scale out and in in place, S2 policy-only change restarts nothing,
  S3 sleep and wake, S4 one start for many first requests, S5 suspend, resume and the cold fallback, S6 re-home an
  asleep instance (each gated by its capability key); the `edge` suite adds W1 armed route, W2 header stripping,
  W3 non-waking traffic, W4 fewest in flight, W5 `hard` and queue, W6 paused page; the `scaler` kit per provider
  (an AMQP 0-9-1 broker, a Kafka-protocol broker and Valkey as CI containers: test-only, never shipped).
- **End to end:** `node-sandbox` (one node; a 3-node pool), `kube-sandbox`; console (edit policy → graph → asleep chip
  → wake; axe and keyboard). **Load:** `ever-one loadtest activator` (A-H38-16), nightly, with the results recorded.

## 7. Phases

1. Workload fields, schema, `scaling` module, trait defaults, capability keys, plugin skeleton (A-H38-1, 12 partly).
2. `decide`, signals sink, `autoscale.reconcile` on fakes, overrides, holds (A-H38-2, 3, 5).
3. Nodes: agent `signals`, `target-node` `scale`, concurrency in the edge (A-H38-4, 7).
4. The activator on one node: HTTP, TCP, idle timers, records, load test (A-H38-8, 9, 16).
5. Pools, internal wake, the suspend and resume seam (A-H38-10, 13).
6. Scalers (A-H38-6).
7. Kubernetes (A-H38-11).
8. Environment schedules (A-H38-14).
9. Meters, events, surfaces, console, docs `docs/platform/scaling.md` (A-H38-12, 15, 17).
