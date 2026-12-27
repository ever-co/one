# Spec H51: Platform for platforms — a vendor runs its customers' code on One: namespaces of tenant functions, a dispatcher that picks the tenant, limits per tenant, and every outbound call under the vendor's control

**Parents:** [H43](../064-functions/spec.md) (the function runtime, trust domains, limits),
[H44](../065-bindings-app-primitives/spec.md) (bindings, the `datapoints` store), [H45](../066-sandboxes/spec.md) (the
egress proxy), [H47](../068-connectivity/spec.md) (custom hostnames), [H20](../041-per-tenant-apps/spec.md),
[H30](../051-security-isolation/spec.md), [H58](../079-microvm-machines/spec.md); the H51 row of the
[README](../hosting/README.md).

---

## 1. What this adds

H20 gives each customer of a vendor an **instance of the vendor's app**. H51 is for a vendor whose customers upload or
generate **code**: a site builder with custom logic, an automation product, an AI app builder, a plugin system. The
vendor builds its own platform on One and One stays invisible to the vendor's customers.

| Piece | Where |
|---|---|
| **Namespaces of tenant code**: kind `dispatch-namespace`, tenants, scripts and versions, the vendor API | new plugin `crates/plugins/dispatch`, schema `p_dispatch` |
| **Dispatch**: binding kind `dispatch`, the built-in dispatcher, the dispatch listener between trust domains | `crates/contracts/dispatch` (T1); platform modules `tenant-router`, `dispatcher`, `outbound` in the runtime image (H43) |
| **Per-tenant limits and fair use** | `tenant-router` module; `crates/contracts/dispatch::limits` |
| **The outbound interceptor**: a policy (H45) or a vendor function in front of every outbound call | `outbound` module; slot `EgressPolicies` (H45) |
| **Isolation modes**: shared process, a process per tenant, a microVM per tenant | contract `tenant-host`, providers `tenant-host-process`, `tenant-host-machine` (H58), `tenant-host-fake` |
| **Usage per tenant for the vendor**, tenant log streams and tail | `dispatch` plugin; system dataset through H44's `datapoints`; H16 logs |
| **Vendor SDK** (TypeScript first) and the console's Platform area | `packages/sdk/one-sdk` (`dispatch` client), `packages/sdk/one-bindings` (types), `packages/plugins/dispatch` |

## 2. User scenarios

1. **A tenant's script goes live (P1).** Vendor `formly` has namespace `forms-prod`. Its back end uploads `acme-hook`
   for tenant `acme` with one API call; within 5 seconds `https://hooks.acme.com/` (a custom hostname with `tenant:
   acme`, H47) is answered by that script. *Test:* fakes for runtime, edge and hostnames; then the real runtime.
2. **The vendor's dispatcher (P1).** `formly`'s dispatch function reads `Ever-Hostname-Tenant`, looks up the plan and
   calls `env.TENANTS.get("acme-hook", { limits: { cpu_ms: 20 } }).fetch(request)`; a missing script gives the vendor's
   own 404 page. *Test:* driver conformance, both dispatcher kinds.
3. **A noisy tenant (P1).** Tenant `spin` burns CPU in a loop at its full request rate. Its requests end with the limit
   error; tenant `acme` in the same process keeps its p99 latency within twice its baseline and loses no request.
   *Test:* the noisy-neighbour load test on the real runtime.
4. **The vendor's key never reaches tenant code (P1).** Tenant code calls `https://api.formly.com/submit`; the proxy
   adds `formly`'s API key. The script cannot read the key from `env`, errors, headers or timing of another host, and a
   call to any host outside the policy is refused and logged. *Test:* the secret-exfiltration suite.
5. **A hostile tenant (P2).** After abuse reports the vendor sets tenant `mallory` to `isolation: vm`: its next request
   is served from its own microVM; nothing else changes for it. *Test:* host conformance on H58's fake.
6. **The vendor bills its customers (P1).** At month end `dispatch.usage` returns requests, CPU milliseconds,
   subrequests, primitive operations and egress bytes per tenant per day; the sums equal the namespace's H24 usage.
   *Test:* fake clock; reconciliation to the unit.
7. **The customer sees its logs (P2).** `formly`'s dashboard opens a live log stream for `acme` with a 10-minute token
   minted by its back end; the stream never shows another tenant's line or a platform field. *Test:* token scope matrix.
8. **A tenant leaves (P2).** `tenants.delete acme` with `purge_data` removes scripts, versions, variables, secrets and
   the tenant's prefixes in bound stores, after an export archive is written. *Test:* nothing with the tenant's id
   remains (scan), control tenant untouched.

## 3. Decisions

### 3.1 Ownership and objects

1. **Plugin `dispatch`** (schema `p_dispatch`; ids `dtn_` tenant, `tsc_` script, `tsv_` script version; no
   `token_prefixes`) depends on no plugin. It registers kind `dispatch-namespace` (H01) and binding kind `dispatch`
   (H44), stores bundles through H11's registry, runs code only through H43's drivers on targets, and compiles outbound
   rules through H45's `EgressPolicies`.
2. **A namespace** is a resource in an environment of the vendor's project: `{ isolation, dispatcher, outbound, defaults
   { limits, variables, bindings[], compatibility_date }, plans { <name>: limits }, caps { scripts, bundle_mib, limits
   }, logs { retention_days, origins[] }, preview }`. Environments, labels, placement, H23 role bindings and H10 history
   (of the namespace's settings) work as for any resource.
3. **A tenant** (`dtn_`) is `{ external_id, plan, status: active | suspended, isolation?, limits?, variables,
   bindings[], tags[], metadata, links { app_tenant?, sandbox_label? } }`. The external id is the vendor's opaque
   `[A-Za-z0-9._-]{1,64}` (H20's rule), unique per namespace; a tenant row is created by the first write that names it.
   A suspended tenant's scripts answer `403 tenant_suspended` before any code runs.
4. **A script** (`tsc_`) is `{ name (^[a-z0-9][a-z0-9._-]{0,62}$, unique per namespace), tenant, tags[] (≤ 8), metadata
   (≤ 4 KiB), triggers, limits?, current_version }`. **Scripts are rows, not H01 resources**: a namespace may hold a
   million of them. A **version** (`tsv_`) is one H43 bundle (decision 4 of H43: an OCI artefact in H11's registry,
   digest-pinned), with its handlers, size, compatibility date and the token that uploaded it. The last 10 versions are
   kept; `rollback` sets `current_version`.
5. **Upload.** `scripts.put` takes modules (ES modules, text, data, WebAssembly) and metadata in one multipart call. One
   assembles the bundle without running anything, checks sizes (H43's bundle limits, lowered by `caps`), stores it and
   answers `201` with the version. With `check: wait` (default) a node of the namespace runs H43's check mode (network
   off, startup limit) within 10 seconds and the answer carries handlers or the load error; a failed check leaves the
   previous version current. Writes are idempotent by `Idempotency-Key` and guarded by `If-Match` on the version. There
   is **no build step** in v1: the vendor sends bundled modules (Q-H51-6).
6. **Bulk and listing.** `scripts.bulk_put` (≤ 100 scripts, ≤ 50 MiB per call) and `bulk_delete` (by names, tag or
   tenant) answer with an operation listing each outcome; `scripts.list` filters by tenant, tag and name prefix with a
   cursor. 20 writes per second per namespace.
7. **Variables, secrets and bindings of tenant code are set by the vendor, never by the tenant.** A script's `env` is
   the namespace defaults, then the tenant's, then the script's. Plain values live in `p_dispatch` (≤ 64 per level, ≤ 5
   KiB each); secrets go through `SecretsBackend` (address `dispatch:<namespace>:<tenant>:<name>`) and reach the process
   as H43 secret files. Bindings name resources of the namespace's environment (H44 kinds `kv`, `blob`, `queue`,
   `analytics`, `service`, `vector`, `flags`); the options `prefix` and `namespace` accept the templates `{tenant}` and
   `{script}`, so one store serves every tenant with its own key space.
8. **Delete and export.** `tenants.export` writes scripts with their versions, metadata, plain variables and the data
   under the tenant's templated prefixes as a spec 019 archive to the workspace's export destination. `tenants.delete`
   removes scripts, versions, variables and secrets; with `purge_data` it also deletes those prefixes (program
   `dispatch.purge_tenant`) and lists stores it could not scope. Deleting a namespace needs the typed name and follows
   H01 decision 11.

### 3.2 Dispatch

9. **Two dispatchers.** `dispatcher: builtin { by: hostname | subdomain | path | header, … }` needs no vendor code: the
   script is taken from `Ever-Hostname-Meta-Script`, else the hostname's tenant's script named by `default_script`, or
   from a subdomain pattern `{script}.<zone>`, a path prefix `/{script}/…` or a header. `dispatcher: function {
   resource, unit }` is the vendor's own H43 function with a binding of kind `dispatch`. The namespace's routes (H06)
   point at the dispatcher; H47 hostname zones may name a namespace route.
10. **The binding** `{ name: "TENANTS", kind: dispatch, target: <namespace> }` gives `env.TENANTS.get(name, { limits?,
    params?, version? })` → a handle with `fetch(request)`; `env.TENANTS.resolve(request)` applies the built-in rules.
    Typed errors: `ScriptNotFound`, `TenantSuspended`, `LimitExceeded { limit }`, `ScriptError`, `Unavailable`. `params`
    (≤ 4 KiB JSON) is visible to the outbound function, never to tenant code.
11. **Crossing the trust domain.** The dispatcher runs in the vendor's trust domain; tenant code runs in the namespace's
    (decision 24). Dispatch calls go one way, to the **dispatch listener** of a namespace process: a socket in a
    directory shared only with the bound dispatcher processes and the agent on one node, the environment network between
    nodes, always with a per-generation key and the mesh's encryption. The `tenant-router` module behind it checks the
    key, finds the script, applies limits and calls it. H43's rule "an invocation never crosses a trust domain" gets two
    exceptions, both made by platform modules, never by tenant code: this listener and the hop to an outbound function.
12. **What tenant code receives:** the request with every `Ever-*` and `ever-*` header removed except `Ever-Hostname`;
    responses lose the same headers on the way back. Tenant code cannot name another script: it has no `dispatch`
    binding.
13. **Loading.** Uploads are not pushed to nodes. A node learns a script on first use (`dispatch.lookup`: name → digest,
    tenant, limits, env references; answered by One in ≤ 200 ms and cached) and drops it on `dispatch.invalidate` (sent
    to the namespace's nodes within 5 s of a change). With the runtime capability `dynamic_load` (H43's probe, a new
    key) the script is loaded into a running process on its first call and unloaded after `idle_unload` (10 minutes) or
    under memory pressure. Without it the agent renders generations that hold the scripts called in the last 24 hours; a
    call for a script outside the generation is held while the next generation starts. With the link down cached scripts
    keep serving; unknown ones answer `503 script_unavailable`.
14. **Cold-start budgets** (published): dynamic load ≤ 50 ms plus module evaluation (bundle on the node), ≤ 400 ms with
    a bundle pull; generation path ≤ 2.5 s p95, request held ≤ 5 s then `503` with `Retry-After`; a per-tenant process ≤
    600 ms; a per-tenant microVM ≤ 1 s from its snapshot (H58).
15. **Scheduled and queue-triggered scripts.** `triggers.schedules[]` (≤ 5 per script, H19's grammar, minimum interval 1
    minute) are pushed eagerly to the namespace's schedule owner (H43 decision 29) and fire through the tenant-router
    with the tenant's limits. `triggers.queues[]` make the script the push consumer of a `queue` resource of the
    environment (H44 decision 22, new consumer target `dispatch`). Both are recorded as H43 invocations with `tenant`
    and `script`.

### 3.3 Limits and fair use

16. **Per-tenant limits** (`TenantLimits`; each inside H43's operator maxima and the plan's H24 quotas):

    | Limit | Default | When it is hit |
    |---|---|---|
    | CPU time per request / per event | 50 ms / 5,000 ms | the invocation ends; caller gets `LimitExceeded { cpu }`; built-in dispatcher: `503`, header `ever-limit: cpu` |
    | Memory per isolate | 128 MiB | the isolate ends; `503`, `ever-limit: memory` |
    | Subrequests per invocation | 50 | the call throws `SubrequestLimitError` inside tenant code (catchable) |
    | Duration per request | 30 s | `504`, `ever-limit: duration` |
    | Requests per second per tenant (burst ×2) | 100 | `429` with `Retry-After`, before any code runs |
    | Concurrent requests per tenant | 20 | queued ≤ 1 s, then `429` |
    | Daily budget (requests, CPU ms), optional | none | `429 budget_exhausted` until 00:00 UTC or a raise |
    | Storage under the tenant's prefixes (bytes, keys) | 1 GiB, 1,000,000 | the write throws `QuotaExceededError` |
    | Scripts per tenant; log bytes per tenant per day | 10; 10 MiB | upload refused; logs sampled with a marker |
17. **Layers:** namespace `defaults` → the tenant's `plan` → the tenant's own `limits` → the script's → per-call
    `limits` from the dispatch function, which may lower any value and raise only up to the namespace's `caps.limits`.
    The effective table of a tenant is `dispatch.tenants.limits`. Enforcement is H43 decision 25's (runtime limit where
    the probe has it, the watchdog otherwise); rates, concurrency and budgets are the tenant-router's.
18. **Fair use on shared processes.** (a) Admission is deficit round-robin across tenants by CPU milliseconds used in
    the last 10 seconds, once a process is at its concurrency. (b) A tenant above `cpu_share_pct` (25 %) of its process
    for 10 seconds has new requests delayed up to 1 second, then `429 fair_use`. (c) Three watchdog strikes in ten
    minutes move the tenant to its own process (H43 decision 16) and raise `dispatch.tenant_quarantined`. (d) Every
    process has cgroup limits, so a namespace cannot starve a node.
19. **Every limit hit is visible to the vendor**: event `dispatch.limit_reached` (one per tenant, limit and 5 minutes),
    a counter in usage, a line in the tenant's log stream. The vendor may set error pages per status.

### 3.4 The outbound interceptor

20. **Every outbound call of tenant code is intercepted**: H43's guard hands each `fetch` and socket to the `outbound`
    module; nothing leaves a namespace process another way (H45 decision 20's "no other route" applies to the process).
    Private, loopback, link-local and metadata ranges are never reachable.
21. **Mode `policy`** (default): one H45 `EgressPolicy` per namespace, narrowed per plan or tenant: `default:
    allow_public | deny`, `allow[]`, `presets[]`, `log: all | denied`, and `inject[]` for the vendor's credentials (H45
    decision 26: the proxy adds the secret for the declared host; the code holds nothing). Default for a new namespace:
    `allow_public`, `log: denied`.
22. **Mode `function`**: a unit of the vendor's function receives every outbound HTTP request as `fetch(request, env,
    ctx)` with `ctx.dispatch { namespace, tenant, script, params }` and may block, rewrite, sign or count it before
    calling on. It runs in the vendor's trust domain with the vendor's secrets, its own calls do not re-enter, raw
    sockets are refused unless the policy lists the host, and `on_error` is `fail_closed` (default) or `bypass`. The
    policy of decision 21 still applies underneath.
23. **Tenants never see the vendor's secrets.** Tenant `env` holds only what the vendor set for that tenant or marked
    `expose_to_tenants` at namespace level; dispatcher and outbound functions keep their own `env`; injected values
    exist only in the proxy (H45 decisions 26–27); H30 decision 18's redaction covers tenant logs.

### 3.5 Isolation

24. **Trust domains.** A namespace process hosts one trust domain: `(workspace, project, environment, namespace)` in
    mode `shared`, plus the tenant in the other modes. It never hosts the vendor's own functions. Third-party code
    raises the minimum H30 level of namespace processes to `sandboxed` wherever the target offers it and to `hardened`
    elsewhere; a vendor may accept `trusted` on its own servers with an audited flag.
25. **Modes** (`isolation` on the namespace, overridable per tenant; contract `tenant-host`):

    | Mode | What separates tenants | Density per node | Cold start | Cost to the vendor |
    |---|---|---|---|---|
    | `shared` (default) | isolates in shared processes, shards by tenant hash | thousands of active tenants | decision 14 | CPU time only |
    | `process` | one runtime process and container per tenant (own cgroup, network namespace, egress identity), idle-stopped after 5 minutes (H38) | hundreds | ≤ 600 ms | CPU time; memory reserved while awake |
    | `vm` | one H58 microVM per tenant, suspended when idle | tens to hundreds | ≤ 1 s | `MachineVcpuSeconds` (H58) |
26. **What `shared` does not give.** Isolates are fault containment, not a security boundary (H43 decision 14): a tenant
    that breaks the runtime could read memory of tenants in its process. `shared` is for code the vendor generates or
    reviews, or for low-value data; the console and the docs say so where the mode is chosen.
27. **Threat model additions** (H30, next free boundary numbers): tenant ↔ tenant in one process; tenant ↔ the vendor's
    secrets and dispatcher (header stripping, no `dispatch` binding, `params` hidden); tenant ↔ node and other
    workspaces (the H30 level); the upload path (bundles are data to One; evaluation only on nodes); outbound (metadata
    and private ranges, DNS, placeholders); the dispatch key (bound to namespace and generation); tenant text shown in
    the vendor's console and logs (escaped).

### 3.6 Beyond functions

28. **A tenant workload may also be a container or a sandbox; H51 does not re-specify them.** A tenant's `links` names
    its H20 tenant instance or the label of its H45 sandboxes. A hostname's `origin` (H47 decision 47) routes a tenant
    on its own instance; a dispatch function reaches a sandbox through H45's `sandbox` binding and an instance through a
    `service` binding or H40's replay header. The Platform area and `dispatch.usage` join the three by tenant id.

### 3.7 Metering, logs, tail

29. **Usage per tenant.** The tenant-router and collector aggregate per tenant, script and minute: requests, errors, CPU
    ms, wall ms, subrequests, cold starts, limit hits; H44's gateway adds primitive operations and H45's proxy egress
    bytes, both labelled with the tenant. The agent uploads `dispatch.usage` windows (idempotent, buffered like H43's).
    One keeps hourly rollups in `p_dispatch.usage_hourly` (400 days) and writes each window as data points into the
    system dataset `_tenant_usage` of the environment (H44 `datapoints`, 90 days), which the vendor may query, bind
    (`analytics`, `read`) and join with its own data points.
30. **The usage API:** `dispatch.usage { namespace, tenant?, from, to, group_by: tenant | script | day | hour, metrics[]
    }`, an NDJSON and CSV export, and the daily event `dispatch.usage_closed` per namespace for the vendor's billing
    run. Sums per namespace equal the H24 usage of the namespace resource.
31. **One bills the vendor (H24), with no new priced meter.** Tenant code is H43 usage of the namespace resource:
    `FunctionRequests` (zero-rated) and `FunctionCpuMs` (at cost on Ever-managed shared capacity); `vm` mode is H58's
    `MachineVcpuSeconds`; stores and egress are H44's and H24's. There is no fee per script or per tenant (they are not
    time). Quota keys: `dispatch.namespaces` 1 / 10 / 100, `dispatch.scripts` 100 / 10,000 / 1,000,000,
    `dispatch.awake_tenant_hosts` 10 / 200 / 5,000. Self-hosted: nothing.
32. **Tenant log streams.** Log entries of tenant code carry `namespace`, `tenant`, `script`, `script_version` (H16,
    source `runtime`). `dispatch.logs.query` and `dispatch.logs.tail` (≤ 10 tails per namespace, ended after 15 idle
    minutes) serve the vendor. `dispatch.logs.token { tenant, ttl ≤ 1 h }` mints a signed, read-only token for one
    tenant's stream, usable from a browser at `/v1/dispatch/logs/stream` when the origin is in the namespace's
    `logs.origins`; the **tenant view** drops node, process and address fields.

### 3.8 Targets, previews, regions

33. **Kubernetes targets.** Shared processes are Deployments per shard (H43 decision 33's shape); `process` mode is a
    Deployment per awake tenant, scaled by H38's cluster activator, at most 500 per cluster namespace; `vm` mode needs a
    RuntimeClass at H30's level `vm`, else it is refused naming the missing capability. The outbound policy needs H45's
    cluster proxy; without it only mode `function` and the in-process guard apply and the console says so. Scripts are
    data: on GitOps targets the Deployments are in Git and scripts load through the in-cluster agent.
34. **Single-node installs** (H35) run `shared` and `process`; `vm` needs hardware virtualisation (H58). Without a
    columnar engine `_tenant_usage` uses the `postgres` engine. Nothing needs a service of ours.
35. **Previews and regions.** `preview: empty` (default: a per-ref namespace with settings and no scripts), `tagged`
    (scripts tagged `preview`), or `shared` (the template's scripts, read-only, never from production). With H56 a
    namespace placed in several regions serves each script in every region; usage rolls up per region.

### 3.9 Surfaces (constitution IX)

36. **Actions.** Namespaces through `resources.*` (H01). `dispatch.scripts.put|get|list|delete|rollback|versions|
    bulk_put|bulk_delete|check`, `dispatch.tenants.list|get|update|suspend|resume|limits|export|delete`, `dispatch.test`
    (send one request as a tenant and return the response with timings), `dispatch.usage| usage.export`,
    `dispatch.logs.query|tail|token`, `dispatch.hosts.list|stop`. **REST** `/v1/dispatch/namespaces/ {ns}/…`. **CLI**
    `ever-one dispatch scripts|tenants|usage|logs|tail|test`. **MCP** tools for each except `logs.token`.
    **Permissions** `dispatch:read`, `dispatch:write` (scripts, tenants), `dispatch:manage` (limits, isolation,
    outbound), `dispatch:logs`, `dispatch:usage`; an H23 token may be scoped to one namespace.
37. **SDKs.** `@ever-one/sdk` gains `client.dispatch` (generated, H36) with helpers `scripts.putFromDirectory`,
    `logs.tail()` as an async iterator and `usage.query`. `@ever-one/bindings` gains the `DispatchNamespace` type, the
    typed errors and the outbound function's context. The Rust SDK follows H36's generator.
38. **Console: the Platform area** (workspace level, shown when a namespace exists): Namespaces → Overview (requests,
    errors, CPU, awake tenants, cold starts); Tenants (search, plan, status, isolation, usage) and a tenant page
    (scripts and versions, limits, variables, live logs, usage, hostnames from H47, linked instance and sandboxes);
    Dispatch (dispatcher, rules, the test tool); Outbound (policy editor or function, recent denials); Limits and plans;
    Usage (export); Settings. Topic `dispatch:<workspace>` (allow-listed: ids, names, status, counts).

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/dispatch`, `crates/dispatch-conformance` | T1 / T6 | new: `NamespaceSpec`, `TenantLimits`, `ScriptRef`, `DispatchUsageWindow`, contract `tenant-host` (`TenantHost`), slot `TenantUsage`; the scenario kit |
| `crates/plugins/dispatch` | T4 | new: kind, binding kind, `p_dispatch`, upload and bundle assembly, lookup, programs, usage, logs, actions, topic |
| `crates/plugins/tenant-host-process`, `tenant-host-machine`, `tenant-host-fake` | T4 | isolation providers (H05 containers; H58 machines; scripted fake) |
| `crates/function-runtime` (H43) | T2 | platform modules `tenant-router`, `dispatcher`, `outbound`; the `dispatch` binding wrapper; capability `dynamic_load`; namespace rendering in every driver |
| `crates/contracts/node-proto`, `crates/runner-agent` | T1 / T2 | `apply.namespaces[]`; commands `dispatch.invalidate`, `dispatch.check`; request `dispatch.lookup`; events `dispatch.usage`, `dispatch.state`; agent module `dispatch` |
| `crates/contracts/deploy`, `functions`, `bindings` | T1 | `Workload.namespaces[]`, `Route.namespace`, capability key `dispatch`; `UsageWindow.tenant`; option templates, consumer target `dispatch` |
| `crates/plugins/target-node`, `kubernetes`; `crates/k8s-render` | T4 / T2 | namespaces in plan, apply and observe; decision 33's manifests |
| `packages/sdk/one-sdk`, `one-bindings`, `packages/plugins/dispatch` | — | decision 37; the Platform area |

## 5. Surfaces

See decisions 36–38.

## 6. Acceptance criteria

- **A-H51-1** With `dispatch` off the installation boots and every H43 and H44 test passes unchanged.
- **A-H51-2** Scenario 1 on fakes and on the real runtime: an uploaded script answers within 5 s; a new version replaces
  it within 5 s on every node; `rollback` restores the previous one.
- **A-H51-3** Upload: a bundle over the cap, a path outside the bundle, a module that throws at load and a stale
  `If-Match` are each refused with a typed error and leave the current version serving; One evaluates no module.
- **A-H51-4** `bulk_put` of 100 scripts returns one outcome per script; 10,000 scripts list by tenant, tag and prefix
  under 50 ms p99 per page.
- **A-H51-5** `dispatch-conformance` passes on drivers `fake` (every change), `workerd` and `node` (nightly), for both
  dispatchers: by name, by hostname metadata, by subdomain, by path; `ScriptNotFound`; `TenantSuspended`.
- **A-H51-6** Tenant code receives no `Ever-*` header but `Ever-Hostname`, cannot set one in a response, has no
  `dispatch` binding, and never sees `params` (planted values).
- **A-H51-7** A call with a wrong or old dispatch key is refused; a dispatcher bound to namespace A cannot reach
  namespace B.
- **A-H51-8** Loading: with `dynamic_load` a first call meets decision 14's budget and an idle script unloads; without
  it a call outside the generation is held and served within 5 s; with the link down cached scripts serve and unknown
  ones answer `503 script_unavailable`.
- **A-H51-9** Each limit of decision 16 produces its documented result and one coalesced event; per-call limits lower a
  value and cannot pass `caps`; the effective table matches `dispatch.tenants.limits`.
- **A-H51-10** Noisy neighbour (scenario 3, real runtime, 50 tenants in one process): the quiet tenants' p99 stays
  within 2× baseline with zero failed requests; the noisy tenant is throttled, then quarantined after three strikes.
- **A-H51-11** Secret exfiltration (scenario 4): a planted vendor secret (dispatcher `env`, an `inject[]` rule, a
  namespace-level value not exposed) is absent from tenant `env`, errors, logs, response headers and every outbound
  capture except the request to the declared host; a placeholder sent elsewhere is blocked.
- **A-H51-12** Outbound: metadata, loopback and private addresses, a denied host, a raw socket in `function` mode and
  DNS for a denied name are all refused and logged with the tenant; `fail_closed` blocks when the outbound function
  throws, `bypass` lets the call through (control).
- **A-H51-13** `tenant-host` conformance passes on `fake`, `process` and `machine` (H58's fake; a real host nightly):
  start on first call within budget, idle stop, restart after a crash, no shared process between two tenants (process
  ids), tenant moved between modes without losing a request.
- **A-H51-14** Namespace processes run at `sandboxed` where the target offers it; a namespace process never hosts a
  vendor function; lowering to `trusted` on own servers writes an audit row.
- **A-H51-15** Schedules fire once per occurrence under the tenant's limits; a queue-triggered script receives batches
  with H44's retry rules; both appear as invocations with tenant and script.
- **A-H51-16** Usage: per-tenant sums for a day equal the namespace's `FunctionRequests` and `FunctionCpuMs` to the unit
  (fake clock, node restart and duplicate uploads included); `_tenant_usage` answers the same query on engines
  `columnar` and `postgres`.
- **A-H51-17** Logs: a tenant token reads only its tenant's lines, without platform fields, only from allowed origins,
  and expires; the eleventh tail is refused; a tenant over its log budget is sampled with a marker.
- **A-H51-18** `tenants.delete` with `purge_data` leaves no row, bundle reference, secret or prefixed key of the tenant
  (scan) and does not touch a control tenant; the export archive verifies.
- **A-H51-19** Kubernetes (`kube-sandbox`): golden manifests for shards and per-tenant Deployments; `vm` mode is refused
  without a matching RuntimeClass; a single-node install passes scenarios 1–4.
- **A-H51-20** Quotas: the script, namespace and awake-host limits refuse with `quota_exceeded` and change nothing
  running.
- **A-H51-21** Load: 100,000 scripts in one namespace, 2,000 awake tenants on one node, 500 uploads per minute: lookup
  p99 < 50 ms on a node cache hit, no generation swap storm (≤ 1 per 500 ms per process), memory within the process
  caps.
- **A-H51-22** Every action of decision 36 is reachable from REST, CLI, MCP (except `logs.token`), the TypeScript SDK
  and the console.

## 8. Not in this spec

The function runtime, its limits table and meters (H43); bindings, stores and the `datapoints` engine (H44); the egress
proxy and sandboxes (H45); custom hostnames and certificates (H47); instances of a vendor's app per tenant (H20);
microVMs (H58); log streams to third parties and traces (H54); a marketplace where vendors sell to One's users (H53);
stateful actors per tenant (H44's later phase); building tenant source code (Q-H51-6); reseller accounts on servers
(H24, H35).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H51-1 | Default isolation mode | `shared`, with the limits of decision 26 stated where it is chosen; `process` and `vm` per namespace or per tenant. |
| Q-H51-2 | Minimum H30 level for third-party code | `sandboxed` where the target offers it, else `hardened`; `trusted` only on the vendor's own servers with an audited flag. |
| Q-H51-3 | Default outbound policy of a new namespace | Public internet allowed, private ranges never, denials logged. A vendor may choose `deny` with an allow-list. |
| Q-H51-4 | A fee per script or per tenant (constitution III bills by time) | None. Scripts and tenants are quotas; CPU time is at cost. |
| Q-H51-5 | Loading code on demand in the runtime build | Both paths are specified; H43's probe (`dynamic_load`) picks one per node. |
| Q-H51-6 | Building tenant source on upload | Not in v1: bundled modules only. Source builds would go through H11's strategy `function` on isolated builders. |
| Q-H51-7 | Scripts as H01 resources | They are not: scripts are rows in `p_dispatch`, so a million scripts cost no release rows; the namespace is the resource. |
| Q-H51-8 | Default per-tenant limits | CPU 50 ms, memory 128 MiB, 50 subrequests, 100 requests per second, 20 concurrent. |
| Q-H51-9 | Log streams straight from a browser | Allowed, with a one-tenant token and an origin allow-list; off until `logs.origins` is set. |
| Q-H51-10 | What `purge_data` deletes | Only prefixes of templated bindings; other stores are listed, not touched. |
| Q-H51-11 | Plugin id and kind name | `dispatch` and `dispatch-namespace` (the id `tenants` is the provisioner's, `app-tenants` is H20's). |

## 10. Constitution check

I (one plugin; `tenant-host` is a contract with a fake and two real providers; runtime drivers are H43's; no sibling
edges) ✓ · II (no new linked dependency; the runtime stays an operated image) ✓ · III (no meter that is not time is
priced; tenant data stays on the environment's capacity; a tenant exports) ✓ · IV (uploads, limits and tenant state
through the outbox) ✓ · V (A-H51-4, A-H51-21) ✓ · VI ✓ · VII (noisy-neighbour and exfiltration tests with controls) ✓ ·
VIII (Postgres only; usage works without a columnar engine) ✓ · IX (decision 36) ✓ · XII ✓ · XIII (D-H0) ✓.

## 11. Additions to other specs

| Spec | Addition |
|---|---|
| H01, H06 | kind `dispatch-namespace`; workload fields `Workload.namespaces[]`, `Route.namespace` (a route whose upstream is a namespace's dispatcher) |
| H03, H04, H05 | capability key `dispatch`; `apply.namespaces[]`; commands `dispatch.invalidate`, `dispatch.check`; request `dispatch.lookup`; events `dispatch.usage`, `dispatch.state` |
| H43 | trust domains may carry `namespace` and `tenant`; the dispatch listener and the outbound hop (the two cross-domain calls, made by platform modules); platform modules `tenant-router`, `dispatcher`, `outbound`; capability `dynamic_load`; lazily loaded units; `UsageWindow.tenant` and `.script`; quarantine by tenant; `Invocations` target `namespace/script` |
| H44 | binding kind `dispatch` registered by this plugin; option templates `{tenant}`, `{script}`; quotas per prefix; push consumer target `dispatch`; operation counters labelled by tenant; system dataset `_tenant_usage` |
| H45 | `EgressPolicies` compiles per namespace, plan and tenant; the proxy takes the tenant from the guard's authenticated hop in shared processes; sandbox label `ever.tenant` |
| H47 | a hostname zone may target a namespace route (its §11 row already names the headers) |
| H20 | `links.app_tenant` pairs a dispatch tenant with a tenant instance; the external id rule is shared |
| H30, H58 | minimum level for third-party code; decision 27's boundaries; a machine template for the runtime image with a warm snapshot |
| H38 | activator keys `dispatch:<namespace>:<tenant>`; idle stop of tenant hosts |
| H16, H17, H54 | log fields `namespace`, `tenant`, `script`, `script_version` and the tenant view; events `dispatch.*`; stream filters by namespace and tenant |
| H23, H24, H36 | token scope `namespace`; the quota keys of decision 31; SDK, CLI and MCP parity for `dispatch` |
| H12, H48, H56 | preview hook for the kind; `ever-one dev` runs a namespace from a local directory; scripts served in every region of a namespace |
