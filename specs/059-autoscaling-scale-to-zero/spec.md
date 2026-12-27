# Spec H38: Autoscaling and scale to zero — one policy scales any workload on any target, and an idle one sleeps until the next request wakes it

**Parents:** [H01](../022-resource-model/spec.md) (decision 29: `Process.autoscale`), [H02](../023-durable-programs/spec.md),
[H03](../024-compute-targets/spec.md), [H05](../026-node-runtime/spec.md), [H06](../027-edge-domains-tls/spec.md),
[H07](../028-kubernetes-targets/spec.md), [H10](../031-releases-deployments/spec.md), [H16](../037-observability/spec.md),
[H24](../045-billing-quotas/spec.md), [H26](../047-node-pools/spec.md); the H38 row of the [README](../hosting/README.md).

---

## 1. What this adds

Without H38 a process runs a fixed number of replicas and a stopped workload answers nothing. H38 gives every workload
one **autoscaling policy** that every target executes, **scalers** for signals that are not requests, and the
**activator**: the edge keeps a request for a sleeping workload, starts it, waits for health and forwards.

| Piece | Where |
|---|---|
| **The policy**: `Process.autoscale`, `Port.concurrency`, `Route.wake` | `crates/contracts/deploy::workload` (additive); `scaling.schema.json` in `crates/contracts/resources`; App manifest v2 |
| **The `autoscale` plugin**: scale state, the control loop, overrides, holds, history, scaler bindings, schedules | new plugin `crates/plugins/autoscale`, schema `p_autoscale` |
| **The scaling seam**: slots `Scaling`, `ScaleSignals`; `WorkloadTarget::scale`, `wake`, `sleep`; four capability keys | `crates/contracts/deploy` (new module `scaling`; `workload_target`) |
| **The `scaler` contract** for external signals: `scaler-fake`, `-http`, `-valkey`, `-amqp`, `-kafka`, built-in `metric` | new `crates/contracts/scaler` (T1); clients in new T2 crate `crates/scalers`; one plugin per kind |
| **The wake contract** and balancing by in-flight count | `crates/contracts/edge` (additive), `edge-caddy`, `edge-fake` |
| **The activator**: holds, wakes, forwards, times idleness per instance | `ever-one activator`, a process the node agent supervises; agent modules `sleeper`, `signals` |
| **Kubernetes mapping**: HPA v2 from the policy, One's loop through the `scale` subresource, the cluster activator | `k8s-render`, `kubernetes` plugin (H07) |
| **Environment schedules**: active hours, pause when idle, pause and resume by hand | `autoscale`; `p_resources.environments.state` |

## 2. User scenarios

1. **An app sleeps and wakes (P1).** `web` (`min 0`, `max 5`, idle 300 s) gets no request for five
   minutes; the agent stops its last instance and the resource reads `asleep`. The next request is held while the
   instance starts and passes readiness, and is answered in under 2 s. *Test:* `node-sandbox`; control: `X-Ever-Wake: no`.
2. **Out and back (P1).** 100 requests in flight against an `inflight` target of 20 take `web` from 1 to 5
   instances within 60 s; when the load stops it returns to 1 in single steps. *Test:* equals `autoscale.simulate`.
3. **A worker follows its queue (P1).** `worker` (no route) targets 100 messages per instance on scaler `jobs`: a
   backlog of 950 gives 10 instances, an empty queue for 300 s gives 0, the first new message gives 1 within one poll.
4. **The same policy on a cluster (P1).** CPU-only → an HPA; a request target → One sets the `scale` subresource;
   `min 0` → the cluster activator wakes it. *Test:* `kube-sandbox`.
5. **A preview costs nothing overnight (P1).** Asleep after 10 idle minutes; a signed-in request wakes it, a crawler not.
6. **Staging keeps office hours (P2).** Start `0 8 * * 1-5`, stop `0 19 * * 1-5`, `Europe/Berlin`: at 19:00 everything
   stops, the database included; every surface reads "Paused, resumes Mon 08:00"; a developer resumes it for two hours.

## 3. Decisions

### 3.1 Ownership and model

1. **A new plugin `autoscale`** (no `token_prefixes`; ids `scl_` scaler binding, `sce_`
   scale or wake event, `hld_` hold) owns scale state, the control loop, history, scaler bindings, holds and
   schedules, and depends on no plugin. It replaces H26 decisions 39–40 and H07 decision 18's mapping.
2. **The policy is part of the resource spec, so of the release** (it rolls back with it): `Process.autoscale` (the
   field H01 decision 29 reserved), `Port.concurrency` (decision 20), `Route.wake` (decision 22), accepted by kinds
   `app`, `stack`, `service`, `zero-site`, `tenant-instance` and carried by App manifest v2. Absent fields stay out of
   the canonical JSON (existing hashes hold); values are integers or enums. **A change to these objects alone is
   `update-in-place`** in every adapter: no restarts. Counts, overrides, sleep state and holds are runtime state.
3. **`Autoscale`:**

   | Field | Default | Meaning |
   |---|---|---|
   | `min` | 1 | lowest count; `0` = may scale to zero (needs `idle`, or an `external` target) |
   | `max` | `max(min, 1)` | highest count; schema ≤ 1,000; plan limit in decision 36 |
   | `targets[]` (≤ 6) | — | `{ metric, value, percentile?, scaler?, activation? }` (decision 5) |
   | `cpu_target_pct`, `memory_target_pct` | — | H07/H26's fields, kept as shorthand for a `cpu` / `memory` target |
   | `up`, `down` `{ window_seconds, step_percent, step_count, period_seconds, cooldown_seconds }` | up 0, 100, 4, 15, 0; down 300, 0, 1, 60, 60 | damping (decision 7) |
   | `tolerance_pct`, `warmup_seconds` | 10, 30 | no change inside ± tolerance; a new instance is left out of CPU and memory means while warming up |
   | `on_missing { after_seconds, replicas? }` | 300, — | decision 8 |
   | `idle { after_seconds, action, streams, wake_on[] }` | 300, `stop`, `keep_awake`, all the target supports | only with `min 0` (decisions 25, 31) |

4. **Nothing breaks without it.** With the plugin off the `Scaling` slot is empty: adapters run `Process.replicas`
   and the resource shows `AutoscaleInactive`. A policy a target cannot execute is refused at placement, naming the
   capability key (`scale_signals[]`, `scale_to_zero`, `wake_protocols[]`, `suspend_resume`; additive to H03 decision
   7a), by a `SpecCheck` that also enforces decisions 9, 14, 28 and 30. Fixed `replicas`, H10's stop and start, H12's
   `sleep_after_hours`, H20's suspend and `hosting-local` are unchanged.

### 3.2 Policy semantics

5. **Targets** (values: the mean of the last 60 s of 10-second samples; 30 s for `inflight`):

   | `metric` | `value` is | Measured by | Scales in |
   |---|---|---|---|
   | `cpu`, `memory` | % of the limit per ready instance (1–95) | instance nodes (`proc_cpu_percent`, `proc_memory_bytes`) | yes |
   | `rps` | requests per second per ready instance | edge nodes | yes |
   | `inflight` | requests in flight (connections on a `connections` port) per ready instance; default: `soft` of the first routed port | edge nodes, the activator | yes |
   | `latency` | milliseconds at `percentile` (`p50`, `p95` default, `p99`) | edge nodes | **no**: it only scales out |
   | `external` | units of scaler `scaler` per instance; `activation` (default 1) is the reading that leaves zero | a scaler (decision 11) | yes, to zero |

6. **Formula.** Per target `want = ceil(ready × current / value)`; for `external`, `want = ceil(reading / value)`;
   `raw = max(want)` over targets with a fresh value. With no ready instance, request targets use `ready = 1`.
7. **Damping.** (a) Inside tolerance on every target nothing changes. (b) Going out uses the **lowest** `raw` of the
   last `up.window_seconds`; going in the **highest** of the last `down.window_seconds`. (c) Per `period_seconds` the
   count moves by at most `max(step_count, ceil(count × step_percent / 100))`. (d) No scale-in within
   `down.cooldown_seconds` of a scale-out, and the reverse. (e) The result is clamped to `[max(min, 1), max]`; only
   decisions 14 and 25 reach zero. `decide(policy, state, samples, now)` is pure; each decision keeps its inputs.
8. **Missing metrics.** A target is stale when its newest sample is older than three intervals. A stale target never
   scales in; scale-out continues on fresh ones. All stale for `on_missing.after_seconds` → `MetricsMissing`; the
   count holds or moves to `on_missing.replicas`. While upstream errors are ≥ 20 % of requests over 60 s, `rps` and
   `latency` do not scale out (`ScaleGuard`): a failing app must not multiply itself.
9. **Bounds.** Scale-out stops with `ScaleLimited { reason }` at `max`, at a quota (decision 36; reserved through
   `Quotas::reserve` first), during a spend-cap pause on Ever-managed capacity, and on `Capacity` or `Insufficient`
   from the target. `singleton` and `restart: never` processes, and processes mounting a volume that is neither shared
   nor per-replica (H13), are refused a `max` above 1.
10. **Override and pause.** `autoscale.scale { process, replicas, minutes? }` pins the count (inside quotas; `0` only
    where decision 30 allows) until expiry or `autoscale.clear_override`; `autoscale.pause` freezes count and idle
    timer until `autoscale.resume`. Both are audited. `resources.stop` (H10) suspends the policy and never wakes.

### 3.3 Scalers on external signals

11. **Contract `scaler`** (T1): `Scaler { kind(), config_schema(), read(cx, binding) -> ScalerReading { value, at,
    detail }, test(cx, binding) }` in registry `Scalers`. A **binding** (`p_autoscale.scalers`: name, kind,
    configuration, `auth_ref`, vantage, interval 15–300 s, default 30) belongs to a project or one environment and is
    named by `targets[].scaler`. `auth_ref` is an H09 expression resolved just in time; no credential is stored.
12. **Kinds in v1:** `fake` (`scaler-fake`: a scripted series with faults); `metric` (built in, through
    `MetricsStores`: an H16 `MetricQuery` over any catalogue series, a process's own `app_*` series included); `queue`
    (backlog and oldest age of an H44 queue; registered by H44's queue plugin); `valkey` (`scaler-valkey`: list
    length, stream group lag or pending count on Valkey and protocol-compatible servers); `amqp` (`scaler-amqp`:
    ready messages of a queue, AMQP 0-9-1 passive declare); `kafka` (`scaler-kafka`: consumer-group lag summed over a
    topic's partitions, Kafka protocol); `http` (`scaler-http`: one number at a JSON pointer of an HTTPS response).
13. **Vantage.** `one`: the worker reads a public address through `crates/outbound`. `target`: the reading runs on a
    node of the resource's target (new agent command `scaler.read`; the agent links the same clients), so it reaches
    `<resource>.<env>.internal` and private brokers. Five failed reads in a row → `failing`; its target is stale.
14. **A worker with no endpoint** scales on `cpu`, `memory` and `external` only. `min 0` needs an `external` target:
    the loop itself goes to zero when every reading is below `activation` for `idle.after_seconds`, and back to
    `max(1, raw)` at the first reading at or above it. No request path is involved.

### 3.4 Execution

15. **Signals, not polling.** Agents push a `signal` frame (`node-proto`, additive; fields in plan §2) per process
    with a policy, every 10 s while a value moved by more than 5 % of its target, else every 60 s: CPU and memory
    from instance nodes, request fields from edge nodes. `compute` passes frames to the `ScaleSignals` slot;
    `autoscale` keeps the last 12 per source and signals a program only when a sample could change its decision.
16. **One program per resource, `autoscale.reconcile`** (H02 reconcile helper; never an in-memory task), reads,
    decides, commits and applies. It wakes on `checkup` (signal, spec change, hold released), at the next window or
    scaler deadline, and every 5 minutes. A quiet resource costs no step in between.
17. **How a decision reaches the target.** Count, history row and outbox event commit in one transaction; then
    `WorkloadTarget::scale` (additive, default `Unsupported`, idempotent by H02's key) applies it. Adapters read
    `Scaling::desired(resource, process)` whenever they compile desired state, so a later rollout keeps the count; no
    release and no rollout program is involved. **Nodes:** the full desired state is re-sent (H05 decision 6); a
    single node adds instances up to its allocatable memory; with the link down the count stays, and idle stop and
    wake still work (both are local). **Pools:** new replicas go through `PoolScheduler::commit` (`Unschedulable` →
    `ScaleLimited`); scale-in removes the newest replica on the fullest node.
18. **Kubernetes.** Only `cpu` and `memory` targets with `tolerance_pct 10` → an **HPA v2** (`minReplicas = max(min,
    1)`, `behavior` from `up` and `down`; mapping in plan §4). Any other policy → **One's loop**: neither HPA nor
    `replicas` is rendered, and `scale` writes the `scale` subresource. With `min 0` the activator moves the workload
    between 0 and 1 (an HPA is inactive at 0). `gitops` targets take only the HPA case with `min ≥ 1`.
19. **Rollouts, holds, maintenance.** A **hold** (`Scaling::acquire_hold(subject, reason, ttl)`) keeps a resource or
    environment awake and its count frozen until release or expiry: it is woken if asleep, and nothing scales in,
    sleeps or pauses. `deployments.rollout` holds from `apply` to its end, and H10's pipeline to the end of its
    verification window, so **a deploy wakes an asleep resource and is health-gated like any other**; it rolls the
    count at its start. H15 backups, H18 sessions, H19 `exec`-mode runs, H14/H29 maintenance and H26 drains take
    holds. Scaling never interrupts a rollout and never waits for a maintenance or deploy window.

### 3.5 Per-instance concurrency

20. **`Port.concurrency { kind: requests | connections, soft, hard, queue_ms }`** (defaults: `requests`, unset,
    unlimited, 10,000). The edge sends a request to the ready instance with the fewest in flight and never to one at
    `hard`; when all are at `hard` it queues up to `queue_ms`, then answers `503` with `Retry-After: 1`. `soft` is the
    default `inflight` target. H26's service VIPs do not enforce limits.

### 3.6 The activator and scale to zero

21. **Where it runs.** `ever-one activator` is a separate process per node, supervised by the agent and surviving
    agent updates. **It is in the data path only while a process may sleep or sleeps** (`min 0` and a count of 1 or
    0: "armed"); from two instances up the edge routes straight to them. While it is down, armed routes answer `503`,
    `Retry-After: 1`, and no instance is stopped. The node holding the last instance is its **home**: its activator
    serves that process for every edge node. An asleep instance keeps its assignment, its stopped container and its
    image, so a wake is a start, never a pull.
22. **The wake contract** (`crates/contracts/edge`, additive): `HttpRoute.wake`, `L4Route.wake`, upstream kind
    `activator`, `EdgeState.activator`; compiled from `Route.wake { hold_seconds 30 (1–300), max_held 200 (≤ 2,000),
    crawlers false, no_wake_paths ["/robots.txt", "/favicon.ico"], starting_page }`. A provider must send an armed
    route's requests to the activator with `X-Ever-Wake-Target` (client copies are stripped), never retry a
    non-idempotent request, and extend the route's timeouts by the hold.
23. **Holding.** The home activator holds a request for up to `hold_seconds` from arrival: the start budget. One
    wake runs per process; held requests leave in arrival order once readiness passes, at most `hard` at a time. Only
    the head (≤ 64 KiB) is read; the body stays in the socket. Bounds: `max_held` per process, 5,000 per node.
    **Answers,** all `503`: *timeout* → `Retry-After: 5`, `X-Ever-Wake-Result: timeout` (a `GET` accepting HTML gets
    the starting page with a 3 s refresh; gRPC gets `grpc-status: 14`), and the start continues; *start failed* (an
    H05 typed error, or two crashes before readiness) → `Retry-After: 60`, result `failed`, event
    `resource.wake_failed`, next attempt after 5 s doubling to 60 s; *queue full* → `Retry-After: 1`, result
    `overflow`; *no wake* (decision 26) → `Retry-After: 30`, `X-Ever-Asleep: 1`, `X-Robots-Tag: noindex`.
24. **Protocols.** *HTTP/1.1, HTTP/2, HTTP/3:* the edge ends the client protocol; each request or stream is held
    alone and the client connection stays open. *gRPC and h2c upstreams:* h2c to the instance; a `grpc-timeout`
    shorter than the hold ends at its deadline. *WebSocket and server-sent events:* the upgrade or first request is
    held, then proxied; open streams follow `idle.streams`. *TCP on an L4 route* (any `tls` mode; `wake_on` has
    `tcp`): accepted and held without a byte, then spliced; closed at the timeout. *Internal TCP to a service VIP*
    (`wake_on` has `internal`, decision 28): as TCP. *UDP* never wakes: a UDP exposure cannot have `min 0`.
25. **Idle is decided per instance, by events.** The activator tells the agent when an armed process's in-flight
    count reaches zero and when it leaves zero; the agent's `sleeper` arms one timer at the first and cancels it at
    the second. At expiry, with no hold: stop the instance with H05's `pre_stop` and grace (or suspend, decision 31),
    state `asleep`, event `instance.slept` (buffered while the link is down). No loop visits apps on a timer.
    `idle.streams: keep_awake` counts an open WebSocket, event stream or TCP connection as in flight; `ignore` counts
    it only while bytes moved within `after_seconds`, and closes it before the stop (WebSocket code 1012).
26. **What does not wake:** anything the edge answers itself (redirects, sign-in and basic-auth refusals, IP
    allow-lists, rate limits, the maintenance flag, ACME, H39 cache hits); a request with `X-Ever-Wake: no` (H16
    uptime checks send it and count "asleep" as up); crawler user agents unless `crawlers: true` (a constant list in
    the `edge` contract until H41 supplies one); `no_wake_paths`; agent and pool edge probes, forward-auth calls,
    H10's `probe.http`; DNS queries; H19 `container`-mode runs.
27. **Cold-start records.** Every wake is a history row and a `system` log record: trigger, mode (`start`, `resume`,
    `reschedule`), queue, start, ready and first-byte times, held count, result; H16's catalogue gains `wake_ms{q}`,
    `wake_total{result}`, `scale_desired`, `scale_ready`. A p95 ready time above 80 % of the hold over the last 20
    wakes sets `SlowWake` (event `resource.wake_slow`, once per release).
28. **Internal wake and pools.** While a process is armed or asleep, its H26 service VIP points at a listener of the
    home activator; targets whose agents advertise `services.apply` report `internal` in `wake_protocols`. A process
    another resource references (H09) or lists in `depends_on` may set `min 0` only there; elsewhere placement
    refuses with `internal_wake_unavailable`, naming the caller. An asleep instance counts in the scheduler at the
    pool's `asleep_reserve_pct` (default 0: many sleeping apps fit one node), so a wake begins with a local
    **admission check** (free memory ≥ the request). On refusal the agent sends `wake.request`; One starts the
    instance elsewhere while the home activator keeps holding, then forwards over the mesh: the cold path, inside the
    same hold. An asleep instance on a drained or lost node is re-homed without being started.
29. **Kubernetes.** The cluster agent's manifest adds `Deployment ever-one-activator` (cluster setting `activator`: on
    in `agent` and `in-cluster` modes; `token` mode reports `scale_to_zero: false`). While a process is armed or
    asleep its route's backend is that activator (objects in plan §4); wake and idle stop write the `scale`
    subresource. Request signals on clusters come from the activator, so a process with an `rps`, `inflight` or
    `latency` target always routes through it. `wake_protocols` is `[http]` in v1.
30. **Always on by rule** (`min 0` refused): kind `database` unless its engine driver declares `sleepable` and the
    resource opts in (single instances; never an H29 member); `ha_member` processes; UDP exposures; workers without
    an `external` target; kind `vm`; targets without `scale_to_zero` (`zero-runtime`, `gitops`, `vm-host`).
    **Defaults:** production and protected environments: no policy. Routed stateless processes of H12 preview
    instances (Zero preview refs too): `min 0`, `max 1`, idle 600 s. H20 tenant instances: the `autoscale` of their
    size in the App manifest, else fixed; a suspended tenant never wakes. H22 services: fixed; a template marks
    processes `sleepable`, and the install dialog then offers "sleep when idle", ticked outside production.

### 3.7 Suspend and resume

31. **An optional capability.** `suspend_resume` says a target's runtime can snapshot an instance's memory and resume
    it; H58 implements it for microVM machines through two optional runtime calls, `suspend(instance)` and
    `resume(instance)` (default `Unsupported`: containers stop cold). With `idle.action: suspend` the `sleeper`
    suspends instead of stopping, and the activator resumes instead of starting while a valid snapshot exists.
    **The cold path always remains:** a snapshot is valid only for the same release, configuration, node and boot;
    it is dropped on a new release, a re-home, a host restart and after 7 days; instances above 2,048 MiB are
    stopped, not suspended; a failed resume becomes a cold start inside the same hold.

### 3.8 Environment schedules

32. **One schedule per environment** (`p_autoscale.schedules`): `active_hours { start, stop, timezone }` (two cron
    expressions of H19's `schedule` contract; the state follows the later of their last occurrences),
    `auto_pause_idle_hours` (no request, deploy or hold for that long), `on_request: resume | page`, `exclude[]`.
    Refused on `production` and protected environments unless an owner sets `allow_protected` (audited). Default:
    none; on Ever-managed capacity, non-production environments get `auto_pause_idle_hours: 168`.
33. **Pause and resume** are steps of program `autoscale.environment`. Pause sets every non-excluded resource's count
    to 0 in reverse `depends_on` order (databases too: their data stays on volumes), suspends the environment's
    scheduled jobs (H19) and marks its routes `paused`; resume restores counts in `depends_on` order. **A paused
    resource is started only by One**: by the schedule, a hold (a deployment's included), a request relayed as
    `wake.request` when `on_request` is `resume` (held like a wake), or a holder of `autoscale:deploy` on the
    environment (`autoscale.environments.resume { minutes? }`: awake until the next scheduled stop, or for
    `minutes`; `…pause`). With `page`, or with the link down, the edge answers `503`, `Retry-After` = seconds to the
    next start, `X-Ever-Paused: <reason>`. `environment.pause_upcoming` goes out 15 minutes before a scheduled stop.
34. **How "paused" looks.** `state` (`active`, `paused`), `state_reason` (`schedule`, `idle`, `manual`, `cap`) and
    `state_until` are in every environment answer (REST, CLI `env list`, MCP, console chip and banner). H01's phase
    set gains `asleep`: H05's aggregate reports it when every process is at zero by rule and none failed, with
    condition `Asleep { reason: idle | environment_paused }`; a resource with one process asleep stays `running`.

### 3.9 Meters, limits, events, audit

35. **Meters (to H24).** No new priced meter: billing stays by time (constitution III). `WorkloadMinutes` spans
    follow **running** instances: opened at instance start, closed at exit; an asleep, suspended or paused instance
    has none. Seconds are summed per subject and hour before rounding up, so ten short wakes are not ten minutes.
    Wakes are counted, not priced: `autoscale.usage` gives running seconds, asleep seconds and wake counts per
    resource and day for H24's usage page.
36. **Limits** (declared through `Quotas`; Hobby / Pro / Enterprise): `autoscale.max_replicas` per process 3 / 50 /
    500; `autoscale.scalers` 2 / 50 / 500; `autoscale.min_idle_seconds` 300 / 60 / 60. A wake during a spend-cap pause
    is allowed (a sleeping app is a running resource); scale-out is not. H24's hard cap pauses environments through
    `Scaling::pause_environment` (reason `cap`).
37. **Events and audit.** H17 category `scaling`: `resource.scaled`, `resource.woke` (exist), `resource.slept` [info],
    `resource.wake_failed`, `resource.wake_slow`, `resource.scale_limited`, `resource.metrics_missing` [warning]
    (`resource.metrics_recovered` resolves), `scaler.failing` [warning], `environment.paused`, `environment.resumed`,
    `environment.pause_upcoming` [info]. Automatic decisions go to the history and H16's timeline; every action of a
    person writes an audit row.

### 3.10 Surfaces (constitution IX)

38. **Actions:** `autoscale.status`, `events`, `simulate`, `usage`, `scale`, `clear_override`, `pause`, `resume`,
    `wake`, `sleep`, `autoscale.scalers.list|kinds|create|update|delete|test`, `autoscale.schedules.get|set|delete`,
    `autoscale.environments.pause|resume`; the policy is edited with `resources.update` (one writer of the spec).
    **REST:** `/v1/autoscale/resources/{id}[/events|/simulate|/scale|/clear-override|/pause|/resume|/wake|/sleep]`,
    `/v1/autoscale/usage`, `/v1/autoscale/scalers[/{id}[/test]]`, `/v1/autoscale/scaler-kinds`,
    `/v1/autoscale/environments/{env}/{schedule|pause|resume}`. **CLI:** `ever-one scale status|set|override|clear|
    pause|resume|wake|sleep|events|simulate <resource>` (`set` calls `resources.update`), `ever-one scalers …`,
    `ever-one env schedule get|set|clear`, `ever-one env pause|resume`. **MCP** tools for each (`destructiveHint` on
    `sleep`, `environments.pause`, `scale` to 0). Actions write state and signal programs; none calls a target (H02
    decision 10a). **Permissions** (`hosting_verbs`): `autoscale:read`, `autoscale:deploy` (scale, override, pause,
    resume, wake, sleep, environment pause and resume), `autoscale:write` (scalers, schedules). **Topic**
    `autoscale:<workspace>`: `id, resource_id, environment_id, process, kind, from, to, phase, mode, at`.
39. **Console** (`packages/plugins/autoscale`): a **Scaling** tab on resource pages (H25 `resourceTabs`): the policy
    editor per process (bounds, targets with live values, concurrency, sleep; windows and steps under "Advanced"; a
    simulation on the last 24 h before saving), the live replica graph (desired, ready, each target's ratio, scale and
    wake markers), mode banners, wake history with timings, scalers. `StatusChip` gains `asleep` ("Asleep since 14:02,
    wakes on request") with a "Wake" action; the canvas dims asleep resources. Environment settings get a Schedule
    card; a paused environment shows a banner with "Resume".

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/plugins/autoscale` | T4 | new: `p_autoscale`, programs, consumers, `decide`, the `metric` scaler, quotas, actions, HTTP surface, topic |
| `crates/contracts/deploy` | T1 | `workload`: `Autoscale` grown, `Concurrency`, `RouteWake`; module `scaling` (slots `Scaling`, `ScaleSignals`; `ScaleSample`, `Hold`); `workload_target`: `scale`, `wake`, `sleep`, capability keys, `ProcessObserved.sleep` |
| `crates/contracts/scaler` | T1 | new: trait, registry, types, conformance kit |
| `crates/scalers`; `crates/plugins/scaler-{fake,http,valkey,amqp,kafka}` | T2; T4 | new: read-only clients `http`, `valkey` (`fred`, MIT/Apache-2.0), `amqp` (`lapin`, MIT), `kafka` (five request types on `kafka-protocol`, MIT/Apache-2.0); one plugin per kind |
| `crates/contracts/edge`, `edge-caddy`, `edge-fake` | T1 / T4 | wake fields, upstream kind `activator`, balancing by in-flight count; conformance scenarios |
| `crates/contracts/node-proto` | T1 | `apply`: `sleep`, `concurrency`; commands `instance.wake`, `instance.sleep`, `scaler.read`; frames `signal`, `wake.request`; events `instance.slept|woke|wake_failed` |
| `crates/contracts/resources`, `crates/plugins/resources` | T1 / T4 | `Phase::Asleep`; `scaling.schema.json`; environment `state` columns; `Resources::set_environment_state` |
| `crates/runner-agent`, `crates/server` | T2 / T5 | agent modules `sleeper`, `signals`, `scaler`; subcommand `ever-one activator`; CLI; `loadtest activator` |
| `crates/plugins/{target-node,compute,kubernetes,deploy-fake}`, `crates/k8s-render`, `crates/compute-conformance` | T4 / T2 / T6 | `scale`, `wake`, `sleep`; scheduler weight of asleep assignments; HPA behaviour, One-loop mode, cluster activator; fake sleep and wake; the scenarios of plan §6 |
| `packages/plugins/autoscale` | — | Scaling tab, graph, wake history, scalers, Schedule card |

## 5. Surfaces

See decisions 38 and 39. Lists are keyset-paginated; the graph reads H16's store and the agent ring.

## 6. Acceptance criteria

- **A-H38-1** Additive: golden workload hashes recorded before this spec are unchanged; an adapter implementing none
  of `scale`, `wake`, `sleep` compiles and passes the base suite; with the plugin off, replicas are fixed.
- **A-H38-2** `decide` equals a brute-force reference over 10,000 generated policies and signal series; `latency`
  never lowers the count; stale targets never scale in; the error guard stops request-driven scale-out (control).
- **A-H38-3** A crash at every step of `autoscale.reconcile` applies each decision once; a quiet resource runs no
  step for an hour beyond the 5-minute checkups; a change to `autoscale`, `concurrency` or `wake` alone restarts no
  instance on the fake, a node and a cluster (control: an image change restarts).
- **A-H38-4** Scenario 2 on `node-sandbox` with zero failed requests; scale-out stops with `ScaleLimited` at `max`,
  at a quota and at node capacity.
- **A-H38-5** During a rollout the count is frozen and nothing sleeps; a deploy to an asleep resource wakes it,
  verifies it and releases its hold. While an override or a pause is set the loop decides nothing; both are audited.
- **A-H38-6** `scaler` conformance passes for `fake`, `metric`, `http`, `valkey`, `amqp`, `kafka` (brokers as CI
  containers), from both vantages; no credential is stored or logged (planted secret). Scenario 3 passes.
- **A-H38-7** `edge` conformance on `edge-caddy` and `edge-fake`: fewest in flight wins, no request above `hard`,
  queue then `503` at `queue_ms`, armed route to the activator, a forged `X-Ever-Wake-Target` is stripped.
- **A-H38-8** Scenario 1: wake p95 < 2 s and zero errors over 200 cycles; 100 simultaneous first requests cause one
  start and all succeed; a 100 MiB request body is not buffered. Each answer of decision 23 has its status and
  headers; a timed-out start completes and the retry succeeds; a failing start backs off and emits one event.
- **A-H38-9** Each protocol of decision 24 behaves as written (TCP in each `tls` mode, internal VIP included).
  Nothing in decision 26 wakes (each case with a waking control). An idle instance stops at `after_seconds` ± 2 s by
  its own timer with the link down, reported once on reconnect; `idle.streams` works both ways.
- **A-H38-10** Pools: a request at another edge node wakes through the home activator; with the home node full the
  cold path starts it elsewhere inside the hold; 200 asleep 512 MiB apps fit a 16 GiB node at `asleep_reserve_pct 0`
  (control: 100 gives `Unschedulable`); a lost home node re-homes without starting.
- **A-H38-11** Kubernetes: the CPU-only policy renders decision 18's HPA (golden object); a request policy renders
  none and One scales it; `min 0` wakes through the cluster activator in < 10 s; `gitops` refuses the non-HPA policy.
- **A-H38-12** Each rule and default of decisions 9, 14, 28 and 30: refusals by name; a preview instance gets its
  default; a database sleeps only with the driver flag and the opt-in.
- **A-H38-13** On the fake runtime: resume while the snapshot is valid; a cold start after a new release, a re-home,
  7 days or a failed resume, all inside the hold; an instance above the size limit is stopped.
- **A-H38-14** Schedules: start and stop fire at the right local time across a daylight-saving change; pause and
  resume follow `depends_on`; `on_request: resume` holds and answers, `page` gives the paused answer; a protected
  environment is refused without `allow_protected`; `state` appears on REST, CLI and MCP.
- **A-H38-15** A span exists exactly while an instance runs; ten 30-second wakes in one hour bill 5 minutes; wake
  counts equal the history.
- **A-H38-16** `ever-one loadtest activator`: ≤ 1 ms p99 added at 2,000 requests/s on the armed path; 1,000 sleeping
  processes woken at 50 per second with zero errors; held requests never exceed their bounds.
- **A-H38-17** Events carry only allow-listed fields; every action answers on REST, CLI and MCP; no action route
  calls a target or agent fake (H02's route check).

## 7. Additions to other specs

**H01** phase `asleep`,
decision 2's objects, environment `state`, kind flags `sleepable` and `pausable`. **H03** `scale`, `wake`, `sleep`, four
capability keys, the rollout's hold. **H04** §4's `node-proto` additions. **H05** desired-state `sleep` and
`concurrency`, the `asleep` aggregate, asleep images in the keep set, optional runtime `suspend` and `resume`. **H06**
wake fields, the `activator` upstream, in-flight balancing. **H07** its decision 18 replaced by decision 18 here; the
cluster activator with RBAC for `deployments/scale` and EndpointSlices and a NetworkPolicy rule. **H10** the
pipeline's hold; `stop` suspends the policy. **H12** the preview default. **H14** `sleepable` engines. **H15, H18, H19**
take holds; H19 suspends jobs of a paused environment. **H16** four series; uptime checks send `X-Ever-Wake: no`.
**H17** category `scaling`. **H20, H21, H22** their kinds carry decision 2's objects; decision 30's manifest fields.
**H24** decisions 35 and 36 here. **H25** `StatusChip` `asleep`, `paused`. **H26** its decisions 39–40 move
here; `asleep_reserve_pct`; a VIP may point at an activator; `services.apply` for unpooled nodes. **H44** scaler kind
`queue`. **H49** preview active hours reuse decision 32's object. **H58** `suspend` and `resume`.

## 8. Not in this spec

Adding servers to a pool or nodes to a cluster (H26 decision 14, H28); warm pools of ready instances (H20, H45,
H58); snapshots themselves (H58); holding client connections while a workload sleeps, percentage splits (H40); the
bot policy (H41); the edge cache (H39); functions and request meters (H43); queues (H44); model scaling and
accelerator meters (H46); regions (H56); prices and the usage page (H24); alert rules (H16); preview triggers and
active hours per pull request (H49, on decision 32's object).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H38-1 | Default idle time and hold | 300 s idle (previews 600 s), shortest by plan; hold 30 s, at most 300 s. |
| Q-H38-2 | The reservation of asleep instances in a pool | None (`asleep_reserve_pct 0`); a wake passes an admission check and has a cold path. A pool may set up to 100. |
| Q-H38-3 | The activator: part of the edge provider, or its own process | Its own process beside the agent, provider-neutral; an `edge-native` provider may absorb it. |
| Q-H38-4 | A deploy to an asleep resource | Wakes it: every release is health-gated; the idle timer restarts afterwards. |
| Q-H38-5 | What wakes an instance and what keeps it awake | Crawlers and uptime checks do not wake it (`crawlers: true` or a check setting changes that). Open WebSockets keep it awake (`keep_awake`); `ignore` is the opt-in. |
| Q-H38-6 | Scale-in on latency | Never; latency only scales out. |
| Q-H38-7 | The cluster engine | HPA for CPU and memory, One's loop for the rest; no in-cluster event-driven autoscaler operator is needed. |
| Q-H38-8 | Sleep for databases | Never by themselves; a single instance may opt in; an environment pause stops them. |
| Q-H38-9 | Default schedule for non-production | None on a workspace's own targets; pause after 168 idle hours on Ever-managed capacity; never production. |
| Q-H38-10 | A price for wakes or requests | None: time only, rounded per subject and hour. |
| Q-H38-11 | The bound on `max` | Schema 1,000; plan limits 3 / 50 / 500. |
| Q-H38-12 | A floor by time of day per process; checkpointing containers as a suspend provider | Neither in v1: schedules and overrides cover the first; containers stop cold, H58 machines suspend. |

## 10. Constitution check

I (one plugin; `scaler` and `edge` are contracts with a fake and real providers; slots, no sibling edges) ✓ · II
(`hyper`, `lapin`, `fred`, `kafka-protocol`: MIT or Apache-2.0; brokers run only as CI containers, test-only) ✓ · III
(no credential stored; time-only billing; nothing running is stopped for a quota; policies export with the manifest)
✓ · IV (every scale, sleep and wake through the outbox) ✓ · V (A-H38-3, A-H38-16) ✓ · VI ✓ · VII (a control for every
absence) ✓ · VIII (Postgres only; without the plugin replicas are fixed) ✓ · IX (decision 38) ✓ · XII ✓ · XIII (D-H0;
`hosting-local` unchanged) ✓.
