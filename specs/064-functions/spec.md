# Spec H43: Functions — a handler that starts in milliseconds, costs nothing idle and holds no connection string

**Parents:** [H01](../022-resource-model/spec.md) (kind registry, workload, releases),
[H03](../024-compute-targets/spec.md) (target seam, capabilities), [H05](../026-node-runtime/spec.md) (engine provider,
rollouts), [H30](../051-security-isolation/spec.md) (isolation levels), [H11](../032-builds-registry/spec.md) (builds,
registry), [H44](../065-bindings-app-primitives/spec.md) (bindings, queues), [H24](../045-billing-quotas/spec.md)
(meters), H42 (build output, compatibility dates), H38 (scaling).

---

## 1. What this adds

Without H43 every workload is a container that holds memory while it waits. A **function** is a module with a request
handler, loaded into an isolate inside a shared runtime process: it starts in milliseconds, hundreds of idle ones fit on
one small server, and it is billed by the CPU time it uses. H43 adds the kind, the runtime seam, the limits, the event
handlers and the meters.

| Piece | Where |
|---|---|
| **The `function` kind**: units, routes, triggers, limits, invocation history | new plugin `functions` (`p_functions`) |
| **The `FunctionRuntime` contract** and three drivers: `workerd` (default), `node` (fallback), `fake` | `crates/contracts/functions` (T1); `crates/function-runtime` (T2) |
| **The function bundle** as a signed artefact in H11's registry; build strategy `function` | `crates/contracts/functions::artifact`; an addition to H11 |
| **Workload additions** `functions[]` and `Route.function` | `crates/contracts/deploy::workload` |
| **The agent module `functions`**: trust-domain processes, generations, listeners, invoker, cron, usage | `crates/runner-agent` |
| **Platform modules** in every runtime process: router, internal dispatcher, outbound guard, collector | `crates/function-runtime/modules` |
| **Event and background functions**: queue, schedule, platform event, accepted-then-run | `functions` + H44's queues |
| **Kubernetes mapping** | `crates/k8s-render` |
| **Meters** `FunctionRequests`, `FunctionCpuMs` | `crates/contracts/billing` (additive) |
| WebAssembly component workloads | later phase (decision 34) |

## 2. User scenarios

1. **A function from Git (P1).** Resource `api` (kind `function`, entry `src/index.ts`) deploys on a push and answers on
   its generated domain. *Test:* fakes for source, builder and runtime; then the real runtime in the node sandbox.
2. **Two hundred idle functions (P1).** 200 function resources of one environment sit on a 2 GiB server: one runtime
   process, no per-function process. *Test:* process count 1; resident memory under 512 MiB with all loaded once.
3. **A new version drops nothing (P1).** Under 200 requests/s a release changes the code. *Test:* zero failed requests;
   responses switch from the old release id to the new one; the swap takes under 2 s.
4. **A runaway loop (P1).** `while (true) {}` in one function: its request ends with `cpu_limit_exceeded`, the other
   functions of the process keep answering. *Test:* both enforcement paths of decision 25, selected by the fake's
   capability flags.
5. **A queue handler (P1).** A batch of ten arrives; the handler acknowledges nine and retries one. *Test:* with H44.
6. **A schedule while One is away (P1).** `*/5 * * * *` fires on the node with the link cut; the run is reported when
   the link returns. *Test:* fake clock and partition.
7. **A platform event (P2).** `deployment.succeeded` of the project invokes handler `event`. *Test:* one delivery per
   event; a throwing handler is retried and then dead-lettered.
8. **Accepted, then run (P2).** A request to a `background` route answers `202` at once; the work runs for ten minutes;
   a node restart in the middle re-runs it. *Test:* invocation history shows attempt 2 `succeeded`.
9. **Two workspaces, shared capacity (P1).** Their functions never share a process. *Test:* probe from one function
   for the other's memory, sockets and files fails; process table shows two sandboxes.
10. **The invoice (P1).** The usage page shows requests and CPU milliseconds per function; an idle function shows zero
    and costs zero. *Test:* H24 usage events on the fake clock.

## 3. Decisions

### 3.1 The kind and the artefact

1. **A new plugin `functions`** (schema `p_functions`) registers kind `function` in H01's `ResourceKinds`. It depends on
   no plugin: it builds through `BuildPrograms` (H11), deploys through `DeployRequests` (H10), resolves variables and
   bindings through `ConfigResolver` (H09) and `BindingResolver` (H44), and runs on targets through `WorkloadTarget`
   (H03). Create, update and delete are H01's `resources.*`.
2. **The handler contract.** A unit's entry is an ES module whose default export is an object with any of:
   `fetch(request, env, ctx)` → `Response`; `queue(batch, env, ctx)`; `scheduled(event, env, ctx)`; `event(event, env,
   ctx)`; `email(message, env, ctx)`. `env` carries variables (strings), secrets and binding handles (H44); `ctx` has
   `waitUntil(promise)` and `background`. The API surface is the web-standard one of the runtime; server-runtime
   compatibility modules are a compatibility flag (decision 13).
3. **A function resource has 1–50 units.** Spec: `{ source, build, units[]: { name, entry, routes[], triggers { queues[],
   schedules[], events[] }, bindings[], limits, egress }, compatibility_date, compatibility_flags[], process_scope:
   environment | resource, observability { sample_rate } }`. A hand-written function has one unit `main`; a framework
   build (H42's output directory) yields one unit per function entry, with routes and schedules from its route
   configuration, while its static files go to H39. App manifest v2 gains `functions[]` (additive), each entry
   importing as a `function` resource.
4. **The artefact is a bundle:** `function.json` (schema version, units with entry path and detected handlers, modules
   with type `esm | text | data | wasm`, SHA-256 and size; compatibility date and flags) plus the module files and
   optional source maps. The build adds one generated entry module per unit that re-exports the user's default
   export and adds the named export `__ever_internal` (decision 27). The bundle is one OCI artefact (artifact type
   `application/vnd.ever.function.v1`, a single compressed layer) in H11's registry: digest-pinned in the release,
   signed and retained like an image (H11 decision 31, H01 `keep_set`).
5. **Build: strategy `function`** (an additive H11 strategy, run on H11's builders with H11's isolation, cache and
   secrets rules). With `build.command` the user's bundler runs; without one the default bundler `esbuild` (MIT, a
   binary in the builder image) bundles each entry. The build then loads every unit once in the pinned runtime's
   check mode, with the network off and under the startup limit, to record its handlers and to fail a module that
   throws at load. Size limits (decision 24) are checked here and again at release.
6. **Workload additions** (additive; canonical JSON omits them when empty, so existing hashes hold):
   `Workload.functions[]: FunctionUnit { name, artifact: ImageRef, entry, handlers[], compatibility_date, flags[], env[],
   bindings[], egress, limits, triggers }` and `Route.function` (a unit name, instead of `process` and `port`). A
   `function` resource compiles to a workload with no process.
7. **Versions, releases, routes.** A version is an H01 release (bundle digest, configuration and bindings snapshot,
   workload hash). Deploy, queueing, automatic rollback, manual rollback and promote are H10's; splits and a private
   URL per release are H40's; assets and skew protection H39's. Routes are H06 routes with `Route.function`; generated
   hosts follow H06 decision 12.

### 3.2 The runtime and its seam

8. **The runtime is `workerd` (Apache-2.0)**: an isolate runtime for JavaScript and WebAssembly modules that hosts many
   small services in one process, with every resource handed to code as a named binding. **Fallback: driver `node`**
   — the same bundle served by `node` (MIT) behind a small fetch-server shim, one container per function resource
   through H05 — used where the default cannot run (no image for the architecture, a failed probe) and kept so that
   every surface of this spec survives the loss of the default; it has no isolate density. The third driver is `fake`
   (in memory, for tests). A Rust-native isolate host on the `v8` crate (MIT) stays a later option; it would have to
   rebuild the whole web API surface.
9. **The runtime is never linked into One's binaries.** (a) Its base is moving: upstream is merging a second code base
   into it and its cluster and deploy features are experimental, so the only stable interface is the process. (b) It
   is C++ on a JavaScript engine with its own build system and a steady flow of security releases: as a separate
   image, a fix ships as an image bump, not a rebuild of One. (c) A memory-safety bug in it must never execute inside
   the agent or the API. (d) It stays an operated binary under its own licence, outside One's dependency tree.
10. **The seam is narrow:** process arguments, one generated configuration file, files (bundle directories, secret
    files on tmpfs, sockets) and, reserved for the upstream cluster mode and unused in v1, a bucket; plus signals and
    the exit code. The `FunctionRuntime` driver trait is the only code that knows a runtime: `capabilities()`,
    `render(domain) → RenderedConfig`, `argv(rendered, listeners)`, `check(unit) → CheckReport`, `health(endpoint)`,
    `parse_usage(event)`.
11. **The runtime image** `ghcr.io/ever-co/one-function-runtime:<runtime version>` holds the runtime binary and One's
    platform modules, nothing else. One release pins one digest (plugin setting `functions.runtime_image`; an
    installation may override it); agents verify its signature (H11, H30) before use. Tenant code is never in an image.
12. **A capability probe decides enforcement.** `functions.probe` runs on a node at enrolment and after every runtime
    image change: a short driver suite that records `FunctionCapabilities { per_request_cpu_time,
    per_isolate_cpu_limit, per_isolate_memory_limit, subrequest_limit, compat_min, compat_max, archs[] }` in the
    target's capabilities (H03 decision 7a, new key `functions`). Decision 25 names what happens with and without each.
13. **Compatibility dates** are H42's rule. H43 passes `compatibility_date` and `compatibility_flags` verbatim into the
    runtime configuration, refuses a placement whose `compat_max` is older than the release's date (naming the node's
    runtime version), and gates the behaviour of its own platform modules by the same date. A runtime upgrade is a new
    image and a generation swap per process (decision 22): no maintenance window, rollback = the previous image.

### 3.3 Trust domains and isolation

14. **Isolates are not a security boundary.** They separate functions for fault containment only. The boundary is the
    process and what surrounds it. A **function trust domain** is `(workspace, project, environment, ref_key)`: one
    runtime process hosts exactly one trust domain on a node, so a process never holds two workspaces, two projects or
    two preview refs. `process_scope: resource` gives a function resource its own process.
15. **The process sits inside H30's isolation level.** It is a platform container the agent starts through H05's engine
    provider (labels `ever.kind=function-runtime`, `ever.trust-domain`), so every H30 mechanism applies unchanged:

    | Placement's level (H30 decision 3) | The runtime process |
    |---|---|
    | `trusted` (own servers, the fleet cluster) | a container per trust domain with H05's defaults (non-root, no new privileges, capabilities dropped) |
    | `hardened` (minimum on dedicated capacity) | + user namespace, read-only root, mandatory access profile, workspace network rules |
    | `sandboxed` (minimum on shared capacity) | + H30's sandboxed runtime around the process, a cgroup slice per workspace, the egress policy |
    | `vm` | the workspace's own virtual machine (H30), one process per trust domain inside it |

    A function's minimum level is computed as for any resource (H30 decision 4); placement below it is refused.
16. **Untrusted code and quarantine.** An untrusted preview (H12 decision 9) already has its own trust domain through
    `ref_key` and gets no secrets (H12 decision 11). Tenants' code of a vendor (H51) runs one process per tenant
    namespace at the level H51 sets. A unit that earns three watchdog strikes in ten minutes (decision 25) is moved to
    its own process automatically (`function.quarantined`, H17) until its next release.

### 3.4 Configuration, variables, bindings, network

17. **The configuration is rendered on the node.** H05's node `apply` gains `functions[]` (additive, as H19 added
    `jobs[]`): per unit the bundle digest, plain variables, secret references, resolved bindings, limits, routes and
    triggers; the agent groups units by trust domain. It pulls bundles by digest (H11 grant) into
    `/var/lib/ever/functions/bundles/<digest>/` (read-only, pruned by keep set), leases secret values (H09 decision
    16) into files on tmpfs, and the driver renders the file. No secret value is in the file, the arguments, the
    engine's container configuration or the agent's stored state.
18. **Platform modules** are trusted services loaded from the runtime image into every process; tenant modules cannot
    import or replace them: **router** (the public listener: picks the unit, enforces concurrency and duration,
    answers `202` for background routes), **internal** (the invocation listener), **guard** (every outbound call),
    **collector** (logs and usage), and one **wrapper** per H44 binding.
19. **Variables and bindings.** A unit's `env` is H09's resolved configuration (plain values as text, secrets from the
    tmpfs files) plus one handle per binding. Wrappers call H44's gateway socket, mounted into the process, with a
    per-generation key the agent makes and registers with the gateway (valid only for this trust domain's units); the
    key sits in an inner binding tenant code cannot read. A `service` binding to a unit of the same process is an
    in-process call; any other target goes through the guard to its internal address.
20. **Network.** `egress: public` (default): the internet, never private, loopback, link-local or metadata ranges.
    `declared`: set automatically when the unit has a `network` binding (H44 decision 9); only the declared
    `host:port` entries and bound resources are reachable, for HTTP and for raw sockets. `none`: nothing but bindings.
    The guard enforces this in the process; when H45's egress proxy runs on the node the guard hands every call to it
    (logging and secret substitution are H45's). H30's environment egress policy stays underneath both.

### 3.5 Listeners, generations, health

21. **Listeners are allocated by the agent.** Per process: a public HTTP listener on the environment network, registered
    with the edge (H06) as the upstream of every `Route.function` of the domain, the route adding header
    `ever-function: <unit>` and removing it from client input; an internal invocation socket in a tmpfs directory
    shared only with the agent and the binding gateway; a health endpoint on that socket. Drivers also accept inherited
    descriptors (`ListenerSpec::Fd`), used by `ever-one dev` (H48) and the tests.
22. **A change is a generation swap.** Any change to a trust domain's desired state renders generation N+1: check the
    changed units (decision 5's check mode) → start the new process beside the old → ready → the edge switches
    upstreams with graceful removal (H05's rolling mechanism) → the old process drains (in-flight HTTP up to 30 s;
    interrupted event and background invocations are redelivered by their queue) → stop. Changes within 500 ms
    coalesce into one generation. Budget: p95 swap ≤ 2 s; zero failed requests.
23. **Failure containment, health, offline.** A unit that fails its check fails **its** deployment (H10's rollback
    policy applies); the serving generation is untouched. The agent probes health every 5 s and restarts a dead
    process with H05's back-off; five restarts in ten minutes mark the domain `degraded` with a condition on each of
    its functions. With the link down the node keeps serving its last generation, schedules keep firing, queues keep
    dispatching, and usage is buffered (24 h or 64 MiB, then the oldest minutes merge into hours).

### 3.6 Limits

24. **The published table** (per unit; every breach is a typed error, a counter and a log record):

    | Limit | Default | Per unit (operator maximum) | Enforced by |
    |---|---|---|---|
    | CPU time per HTTP request | 1,000 ms | 10–30,000 ms (300,000) | decision 25 |
    | CPU time per event, scheduled or background invocation | 30,000 ms | 10–300,000 ms (900,000) | decision 25 |
    | Duration per HTTP request (wall clock) | 60 s | 1–900 s | router: `504 function_timeout`, the call is cancelled |
    | Duration per event, scheduled or background invocation | 900 s | 1–900 s (3,600) | internal module |
    | Work after the response (`waitUntil`) | 30 s | (300 s) | runtime; router drops the context |
    | Memory per isolate | 128 MiB | 64–512 MiB (1,024) | decision 25 |
    | Startup (module evaluation) | 1,000 ms CPU | (5,000) | check mode and every load |
    | Bundle size | 10 MiB compressed, 64 MiB unpacked | (50 / 256 MiB) | build and release validation |
    | Subrequests per invocation | 1,000 | 1–1,000 (10,000) | decision 25 |
    | Concurrent requests per unit per process | 100; then 100 queued ≤ 5 s; then `429` | 1–1,000 | router |
    | Request: URL 16 KiB, headers 128 KiB, body 100 MiB | — | body up to 5 GiB streamed | edge (H06) and router |
    | Log output per invocation | 256 KiB, then one truncation marker | — | collector |
    | Units per resource 50; routes per unit 100; schedules per unit 20; variables 256 | — | — | spec validation |
    | Units per process | 500; a further process is started | (2,000) | agent |
25. **Enforcement follows the probe.** *CPU time:* with `per_isolate_cpu_limit`, the runtime ends the invocation
    (`503 cpu_limit_exceeded`). Without it, a **watchdog** in the agent: an invocation in flight longer than
    `4 × limit + 1 s` while its process burns at least 90 % of one core is a strike — the process generation is
    replaced, the unit is marked, and three strikes quarantine it (decision 16) into a process whose cgroup `cpu.max`
    caps it. *Memory:* with `per_isolate_memory_limit`, the runtime's heap limit; without it, the process cgroup
    (`functions.process_memory_mib`, default 1,024): an out-of-memory kill restarts the generation and is a strike for
    the unit in flight at the most kills in the window. *Subrequests:* the runtime's counter, else the guard as a rate
    (limit × invocations started, per 10 s window). The process as a whole always has cgroup limits for memory, CPU
    and pids, so one trust domain cannot starve a node.
26. **Limits are adjustable at three levels:** installation settings `functions.limits` (defaults and maxima), plan
    ceilings through H24's `Quotas` slot (kind `setting`), and the unit's own `limits` inside them; H51 sets them per
    tenant. `GET /v1/functions/limits` returns the effective table for a workspace.

### 3.7 Event and background functions

27. **One internal invocation protocol.** Everything that is not a public request enters as
    `POST /_ever/invoke/<unit>/<handler>` on the internal socket, with `ever-invocation-id`, `ever-attempt` and
    `ever-deadline-ms`. The internal module calls the unit's `__ever_internal` export, which translates the payload
    into the user's handler call and returns `{ outcome, error?, acks?, retries? }`. Both real drivers and the fake
    implement it. Slot `Invocations` (`crates/contracts/functions`) is its client: H44's queue dispatcher and workflow
    turns, the cron evaluator, H40's middleware hook and H51's dispatch use it. An invocation never crosses a trust
    domain.
28. **Queue handlers.** `triggers.queues[]: { queue, batch_size, max_wait_ms, concurrency }` on a unit compiles, at
    release time, into the queue's push consumer (H44 decision 22); a queue with a consumer declared on both sides
    fails validation. The handler receives `batch.messages[]` with `ack()` and `retry({ delaySeconds })`.
29. **Schedules.** `triggers.schedules[]: { cron, timezone }` in H19's grammar (`crates/contracts/schedule`). They fire
    on the node (H19 decision 7), from the agent's evaluator, as `scheduled` invocations: concurrency `forbid`; a
    starting deadline of 60 s, after which the occurrence is `missed` (`function.schedule_missed`). With several
    placements the apply payload names one **schedule owner**; node loss moves it. Preview refs do not fire schedules
    unless the unit sets `triggers.in_previews`. **Relation to H19:** H19 keeps every job that runs a container image
    (cron jobs, one-off commands, host tasks, their history); a function schedule never creates an H19 job and an `app`
    never gets a function schedule.
30. **Platform events.** `triggers.events[]: { types[], scope: project | workspace }` with types from the event
    catalogue (H17's `NotifyEvents`, as H36 exposes it); the payload is H36's webhook payload. A durable consumer in
    `functions` sends each matching event through H44's `Queues` slot into the resource's system queue `_events`
    (created on first use, label `ever.system=function`), whose push consumer invokes `event`: at-least-once, H44's
    retries and dead letters. `scope: workspace` needs `functions:manage`. Events about a function's own invocations
    are never delivered to that function.
31. **Background invocations.** A route with `background: true`: the router stores the request (method, path, query,
    allow-listed headers, body ≤ 256 KiB) in the resource's system queue `_background` and answers `202` with
    `ever-invocation-id`. It is delivered to `fetch` with `ctx.background === true` under the event limits; a failure
    is retried after 1 and 2 minutes, then dead-lettered.
32. **Invocation records.** Event, scheduled, background and manual invocations are recorded
    (`p_functions.invocations`: `inv_…`, unit, handler, trigger, status, attempt, timings, CPU ms, error name; 7 days,
    at most 100,000 per resource). Public requests are counted and logged, not recorded one by one. H44's `email`
    deliveries and workflow turns use the same protocol and records.

### 3.8 Kubernetes targets

33. **A deployment of the runtime.** On a `kubernetes` target H07 renders, per trust domain in the project-environment
    namespace: Deployment `ever-fn-<domain8>` of the runtime image (an init container fetches the bundles by digest
    into an `emptyDir`); a ConfigMap with the generated configuration, whose hash in the pod template makes a rolling
    update (`maxUnavailable: 0`) the generation swap; H07's immutable Secrets for secret values; a Service and routes
    carrying the function header; the RuntimeClass of the isolation level (H30 decision 6); a NetworkPolicy that
    admits the internal port only from the in-cluster agent and H44's gateway. Schedules fire from the in-cluster
    agent; replicas come from H38's policy as H07 maps it. GitOps targets get the same manifests in the pull request.

### 3.9 WebAssembly component workloads (later phase)

34. **Kind `component`, built after phases 1–9.** A workload that is one `wasi:http` proxy component, a fresh instance
    per request. Engine: `wasmtime` (Apache-2.0 with the LLVM exception), in its own host process `ever-wasm-host` per
    trust domain — never in the agent or the API — under the same supervision, generations, listeners, records and
    meters as decisions 14–32; CPU and memory limits are native there (epoch interruption, a memory limit per instance).
    Artefacts are OCI artefacts with a `application/wasm` layer in H11's registry, pushed by any OCI client or built by
    a strategy `component`. Bindings map to the standard interfaces (`wasi:keyvalue`, `wasi:blobstore`,
    `wasi:messaging`, `wasi:config`) served by H44's gateway. On a cluster that reports the SpinKube operator
    (Apache-2.0) in `operators[]`, H07 renders that operator's application object; elsewhere a Deployment of the host.

### 3.10 Observability, meters, scaling

35. **Logs, traces, metrics (to H16).** The collector batches `console.*` output, uncaught errors and one summary per
    invocation (id, unit, handler, status, wall ms, CPU ms, subrequests) to the agent's log intake: `LogEntry` with
    source `runtime` and the hosting fields plus `invocation_id` and `handler`, redacted like any log (H09 decision
    27), sampled by `observability.sample_rate`. `traceparent` is propagated inward and outward and recorded on the
    summary; span storage and export are H54's. New series in H16's catalogue: `function_requests_total`,
    `function_errors_total`, `function_cpu_ms_total`, `function_duration_ms`, `function_in_flight`,
    `function_subrequests_total`, `function_process_memory_bytes`, `function_generation_swaps_total`.
36. **Meters (handed to H24).** The agent aggregates per unit per minute and uploads event `functions.usage`:
    `UsageWindow { resource_id, unit, release_id, target_id, node_id, window_start, requests, event_invocations, errors,
    cpu_ms, wall_ms, subrequests, cpu_source: measured | apportioned, seq }`, idempotent by `(node_id, resource_id,
    unit, window_start, seq)`. `cpu_ms` is the runtime's per-invocation figure when the probe reports
    `per_request_cpu_time`; otherwise each 10 s of the process's cgroup CPU time is apportioned to the invocations of
    that window by wall time. Hourly, `functions` emits H24 usage events `fn:<resource>:<hour>:<meter>:<detail>` for two
    new meters: `FunctionRequests` (`function_requests`; `detail` = `http` | `event`) and `FunctionCpuMs`
    (`function_cpu_ms`; `detail` = `measured` | `apportioned`), attributed to project, environment and resource.
    **Price:** both are recorded on every target for the usage page; only `FunctionCpuMs` on Ever-managed shared
    capacity is priced, at cost (H24 decision 9's vCPU-minute rate ÷ 60,000): CPU time is machine time. The
    `FunctionRequests` rate is zero (Q-H43-7). Runtime and gateway containers are excluded from `WorkloadMinutes`, so
    nothing is billed twice and an idle function costs nothing. Quota keys: `functions.count` (10 / 200 / 2,000),
    `functions.requests_per_day` and `functions.cpu_ms_per_day` on Ever-managed capacity.
37. **What H38 gets.** Scale to zero and autoscaling are H38's. H43 exposes: (a) each trust-domain process as an
    ordinary scalable process with a readiness endpoint and a cold-start budget of 500 ms, so idle stop and the
    activator apply to it unchanged; (b) per unit and per process, the signals in-flight requests, request rate and CPU
    milliseconds, with the concurrency limit as the natural target; (c) a wake call before any internal invocation of
    a stopped process (queue dispatcher, cron evaluator, internal module). Inside a running process an idle function
    costs nothing but its bundle on disk.

### 3.11 Surfaces (constitution IX)

38. **Actions** (beside H01's `resources.*` for the kind): `functions.list|get|check`, `functions.invoke` (a manual
    invocation of a handler with a payload; refused on protected environments without `functions:invoke-protected`),
    `functions.invocations.list|get|retry`, `functions.triggers.list`, `functions.limits.get|set`,
    `functions.processes.list|restart`, `functions.usage`. REST under `/v1/functions/…` (`/v1/functions?project=`,
    `/{id}`, `/{id}/invoke`, `/{id}/invocations[/{inv}[/retry]]`, `/{id}/triggers`, `/limits`, `/processes[/{id}/restart]`,
    `/{id}/usage`). CLI `ever-one functions list|get|check|invoke|invocations|triggers|limits|processes|usage` and
    `ever-one deploy --function <entry>` as the one-line path. MCP tools for each action.
39. **Permissions:** `functions:read`, `functions:write`, `functions:invoke`, `functions:invoke-protected`,
    `functions:manage` (limits, process restart, workspace-scope events). **Topic** `functions:<workspace>`
    (`function.invocation` for recorded invocations, `function.process` state, `function.limit_reached`,
    `function.quarantined`; fields `id, resource_id, unit, handler, status, attempt, node_id`). **H17 events:**
    `function.failed`, `function.limit_reached`, `function.quarantined`, `function.schedule_missed`,
    `function.process_degraded`. **Console:** a Functions list per project; a function page with tabs Overview (units,
    handlers, routes, triggers, bindings), Invocations (history, retry, manual invoke), Limits and usage, Runtime
    (process, generation, node, isolation level); Settings → Function limits for operators.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/functions` | T1 | new: `FunctionRuntime`, `FunctionCapabilities`, artefact manifest, `Limits`, `Invocations` slot, `UsageWindow`, driver conformance scenarios |
| `crates/function-runtime` | T2 | new: drivers `workerd`, `node`, `fake`; configuration renderer; platform modules; generation manager; watchdog |
| `crates/contracts/deploy` | T1 | `Workload.functions[]`, `FunctionUnit`, `Route.function`; capability key `functions` |
| `crates/contracts/node-proto` | T1 | `apply.functions[]`; commands `functions.invoke`, `functions.probe`; events `functions.usage`, `functions.invocation`, `functions.state` |
| `crates/contracts/billing`, `metrics`, `logs` | T1 | meters `FunctionRequests`, `FunctionCpuMs`; the series of decision 35; `LogEntry` fields `invocation_id`, `handler` |
| `crates/plugins/functions` | T4 | new: kind, programs, consumers, limits, invocations, usage, actions, routes, topic |
| `crates/plugins/builds` and the builder image | T4 | strategy `function`, `esbuild`, check mode (an addition to H11) |
| `crates/plugins/target-node`, `kubernetes`; `crates/k8s-render` | T4 / T2 | function units in plan, apply and observe; the manifests of decision 33 |
| `crates/runner-agent` (agent) | — | module `functions`: processes, generations, listeners, invoker, cron owner, usage, probe |
| `crates/plugins/apps`, `resources` | T4 | manifest v2 `functions[]`; import and export |
| `packages/plugins/functions` | — | the console pages of decision 39 |
| image `one-function-runtime` | — | the pinned runtime binary and the platform modules, built in-cluster |

## 5. Surfaces

See decisions 38 and 39. Every page shows the equivalent `ever-one functions …` command; the Invocations tab is live
on `functions:<workspace>` and says "as of {time}" when the stream is down.

## 6. Acceptance criteria

- **A-H43-1** Workloads without `functions[]` keep their golden hashes; manifests without `functions[]` round-trip
  unchanged; every existing suite passes.
- **A-H43-2** The driver conformance suite (load, fetch, streaming, variables, secrets from files, bindings, internal
  invocation, limits, usage report, generation swap) passes on `fake`, `workerd` and `node` in the node sandbox.
- **A-H43-3** A function builds from a repository into a signed artefact, deploys and answers on its generated host; a
  module that throws at load fails the build with its message and serves nothing.
- **A-H43-4** 200 function resources of one environment run in one process (scenario 2's memory bound).
- **A-H43-5** A release under 200 requests/s fails zero requests and swaps in under 2 s (p95 over 50 swaps); ten
  releases inside 500 ms produce one generation.
- **A-H43-6** A unit failing its check fails only its deployment; the serving generation's process id is unchanged.
- **A-H43-7** Functions of two workspaces, two projects or two preview refs are never in one process (property test
  over placements); on a `sandboxed` target the process runs under the sandboxed runtime; a cross-domain internal
  invocation is refused.
- **A-H43-8** No secret value appears in the rendered configuration, process arguments, container configuration,
  agent state, release rows or logs (planted values; a value deliberately printed by the handler shows redacted).
- **A-H43-9** Every row of decision 24 is enforced with its typed error; the CPU and memory rows pass on both
  enforcement paths; three strikes quarantine the unit and the other units keep serving throughout.
- **A-H43-10** `egress: public` cannot reach private, loopback, link-local or metadata addresses (a public host is the
  control); `declared` reaches only declared hosts; `none` reaches nothing.
- **A-H43-11** A queue batch is delivered with per-message acknowledge and retry; a trigger declared on both the
  function and the queue fails validation.
- **A-H43-12** Schedules fire on the fake clock with the link down, once per occurrence across two placements; a late
  start is `missed`; a preview ref does not fire.
- **A-H43-13** A platform event invokes `event` at least once; a throwing handler is retried and dead-lettered; a
  function never receives events about its own invocations.
- **A-H43-14** A background route answers `202` within 50 ms; the work completes; a node restart mid-run produces a
  second attempt that succeeds; the history shows both.
- **A-H43-15** On a cluster sandbox the same function deploys, swaps generations by rolling update with zero failed
  requests, and fires a schedule.
- **A-H43-16** A placement whose runtime is older than the release's compatibility date is refused naming the version.
- **A-H43-17** Usage: counts on the node equal the hourly usage events (replay of the same windows changes nothing);
  `apportioned` windows sum to the process's CPU time within 2 %; an idle function produces no event and no charge;
  the runtime container produces no `WorkloadMinutes`.
- **A-H43-18** Invocation summaries and console output reach the log store with `invocation_id`; the series of
  decision 35 exist; `traceparent` is forwarded.
- **A-H43-19** With the link down the node serves requests, dispatches queues and buffers usage; nothing is lost when
  the link returns within 24 h.
- **A-H43-20** Every action is reachable from REST, CLI and MCP; `functions.invoke` on a protected environment
  without `functions:invoke-protected` is refused.
- **A-H43-21** (later phase) A `component` artefact pushed with a standard OCI client deploys, answers, and is stopped
  by its CPU and memory limits; the same suite passes on the operator mapping in the cluster sandbox.

## 8. Not in this spec

Bindings and every store behind them (H44); the framework build-output directory, presets, adapters and the
compatibility-date policy (H42); the edge cache, static assets and skew protection (H39); splits, release URLs and the
middleware hook that calls a function before routing (H40); autoscaling, idle stop and the activator (H38); the egress
proxy (H45); tenants' code namespaces and dispatch (H51); local emulation (H48); trace storage (H54); stateful actors
(H44 decision 26); functions in languages that need their own interpreter inside the isolate.

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H43-1 | Runtime | `workerd` (Apache-2.0) as a pinned image; driver `node` (MIT) is the fallback behind the same contract. |
| Q-H43-2 | A child process of the agent, or a container through the engine | A container through H05's engine provider (the agent may itself be a container); descriptor passing stays for H48 and tests. |
| Q-H43-3 | Width of a trust domain | Workspace, project, environment and preview ref; narrower on request, never wider. |
| Q-H43-4 | Default outbound access of a function | The public internet only; `declared` once a `network` binding exists. |
| Q-H43-5 | Default CPU limits | 1 s per HTTP request, 30 s per event invocation; operators may raise them. |
| Q-H43-6 | CPU per isolate, which the runtime build can neither limit nor measure | Watchdog, strikes and quarantine; apportioned CPU time, marked as such. |
| Q-H43-7 | A price per request (constitution III bills by time) | Metered, rate zero; CPU milliseconds are priced at cost as machine time. |
| Q-H43-8 | How platform events reach a function | Through a system queue of H44, not through outgoing webhooks. |
| Q-H43-9 | The upstream cluster mode (bucket-held deployments and state) | Unused while experimental; deployments come from One, state from H44. |
| Q-H43-10 | Schedules in previews | Off unless the unit opts in. |
| Q-H43-11 | The licence expression of `wasmtime` in `deny.toml` | Allowed: the exception only adds permissions; it is listed when phase B of this spec adds the crate. |
| Q-H43-12 | Per-request records for public requests | None: counted and logged; only event-type invocations are recorded. |

## 10. Constitution check

I (one plugin; three runtime drivers behind a contract, one a fake; no sibling edge) ✓ · II (`workerd` and `wasmtime`
Apache-2.0, `node` and `esbuild` MIT, all operated binaries or gated crates) ✓ · III (no tenant content in One's
database: bundles in the registry, payloads in H44's queues; CPU time is machine time at cost) ✓ · IV (topic with
allow-listed fields; history works with the stream down) ✓ · V (budgets: swap ≤ 2 s, router overhead p99 ≤ 2 ms in the
node sandbox) ✓ · VI ✓ · VII (driver conformance on fake and real; planted secrets; both enforcement paths) ✓ · VIII
(nothing new is required; the runtime image is pulled on first use of the kind) ✓ · IX ✓ · X ✓ · XI ✓ · XII ✓ · XIII
(D-H0) ✓.
