# Spec H46: Inference fleet — any machine becomes an inference node through Ever Fire, and one endpoint serves its models from the whole fleet

**Parents:** [H03](../024-compute-targets/spec.md), [H04](../025-node-agent/spec.md), [H05](../026-node-runtime/spec.md),
[H26](../047-node-pools/spec.md), [H38](../059-autoscaling-scale-to-zero/spec.md), [H24](../045-billing-quotas/spec.md),
[H30](../051-security-isolation/spec.md), spec 017; the H46 row of the [README](../hosting/README.md).

---

## 1. What this adds

Without H46 One has a gateway that forwards agent instances to model vendors and a node agent that runs containers: no
inference node, no model, no deployment, no key for an app. H46 adds the fleet side. A node gets the **inference role**,
One installs **Ever Fire** on it and drives it, catalog models are placed on nodes by what Fire says fits, and a
workspace **endpoint** serves them under one key, with vendor APIs as an optional fallback.

| Piece | Where |
|---|---|
| **The inference-node role**: install, adopt, upgrade, detach and remove Fire through the node agent | plugin `inference`, program `inference.node`; agent module `fire`; `node-proto` commands `fire.*` |
| **The `serving` contract** (who can serve a model on a target): `serving-fire`, `serving-k8s`, `serving-fake` | new `crates/contracts/serving` (T1) |
| **Fire node API v1 as One consumes it**: client, `fire-fake`, `fire-conformance` | `crates/fire-client` (T2), `crates/fire-fake`, `crates/fire-conformance` (T6) |
| **Fleet view**: nodes, accelerators, engines, loaded models, benchmarks, journal, approvals | `p_inference`; console AI → Inference nodes |
| **Model catalog and the installation model cache** (content-addressed, pre-pull, mirror, garbage collection) | `p_inference`; the `storage` contract; programs `inference.catalog.sync`, `inference.cache.*` |
| **Deployments, replicas, the model scheduler** | resource kind `inference-deployment`; target kind `inference-fleet`; `crates/model-scheduler` (T2) |
| **Autoscaling and scale to zero for models** | H38's policy and loop; scaler kind `inference`; wake requests from the gateway |
| **Endpoints and routing** (replica picker, queue, failover, opt-in vendor burst) | resource kind `inference-endpoint`; slot `FleetTargets` |
| **The data path to a node** (the node opens no listener to the internet) | agent module `infer_relay`; rendezvous path `/rt/inference/{node}` |
| **Spec 017 v1 "gateway for apps"**: keys, public listener, limits, more routes, provider kind `fleet` | `inference-gateway` (an addition: §3.8, §11) |
| **Meters**: accelerator time; tokens as a reported unit | handed to H24 |

## 2. User scenarios

1. **Two machines, one endpoint (P1).** A workstation with one accelerator and a server with two get the
   role; One installs Fire on each; the fleet view shows measured speed; a catalog model with two replicas answers on
   one endpoint with a workspace key; killing a node moves traffic to the other. *Test:* `fire-fake`; two real machines.
2. **A PC that already runs Fire (P1)** is adopted, not reinstalled: models and engines stay, and detaching returns it
   to standalone. *Test:* a fake with a filled store; inventory diff.
3. **A model that does not fit (P1)** is refused before any download, with each node's reason ("needs 31 GiB of
   accelerator memory, 24 GiB usable"). *Test:* fit answers on the fake.
4. **An idle model costs nothing (P1).** With `min 0` it unloads after 15 idle minutes; the next request is held while
   it loads; a streaming caller gets keep-alive comments, not an error. *Test:* fake clock.
5. **Two models share a 12 GiB accelerator (P1).** Both are `on_demand`; a request for the unloaded one swaps it in and
   the lower-priority one out. *Test:* fake residency.
6. **A laptop sleeps (P1).** Its replica leaves routing within 15 s; an endpoint with `on_cold: burst` answers from its
   vendor target; one without holds, then answers `503` with `Retry-After`. *Test:* link drop.
7. **An app gets a key by binding (P1).** `bindings: [{ name: AI, kind: inference, target: assistant }]` gives the process
   `AI_BASE_URL` and `AI_API_KEY`; an unchanged client library of either wire format works. *Test:* e2e.
8. **No internet; a cluster without Fire (P2).** An air-gapped installation imports a model directory, serves nodes
   from its cache and shares no benchmark; the same deployment runs on a Kubernetes target as an engine workload with
   declared resources. *Tests:* `airgap-sandbox`; `kube-sandbox` with a fake accelerator resource.

## 3. Decisions

### 3.1 Ownership and the rule between the two products

1. **A new plugin `inference`** (schema `p_inference`; `hosting_verbs`; ids `cap_` report,
   `acc_` accelerator, `eng_` engine, `mdl_` model, `mda_` artefact, `mce_` cache entry, `bch_` benchmark, `inr_`
   replica, `iap_` approval, `ink_` key) owns nodes, catalog, cache, deployments, replicas, endpoints, benchmarks and
   the replica picker, and is **the workspace surface of all inference**: keys, routes and usage are stored and
   enforced by `inference-gateway` and managed through slot `GatewayAdmin` (decision 49). It depends on no plugin.
2. **One decides what runs where; Fire decides how it runs on that machine.** One holds no engine, driver or
   model-format logic: no engine name in a code path (an engine `kind` is an opaque string, shown only), no memory
   formula, no launch flag, no driver step, no benchmark run. For a machine-specific answer One asks the node (`fit`,
   decision 14) and stores it. A test scans `inference`, `serving-*` and `model-scheduler` for engine names.
3. **Contract `serving`** (T1): trait `ModelHost`, registry `ModelHosts`; providers `serving-fire` (a node with the role,
   through the agent and Fire), `serving-k8s` (an engine workload on a Kubernetes target, no Fire: §3.11) and
   `serving-fake`. Programs, the scheduler and the router call only this trait.
4. **Two resource kinds, one target kind.** `inference-deployment` and `inference-endpoint` are kinds in H01's registry
   (project and environment scoped; specs are releases, so a model or settings change rolls back; export, clone, labels
   and H23 bindings apply). Target kind **`inference-fleet`** (additive to H03 decision 4): one per scope (a workspace,
   or the platform service workspace), covering every inference node of the scope as `vm-host` covers hosts; the model
   scheduler picks nodes. A deployment is placed on it, or on a `kubernetes` target that reports `accelerators`.

### 3.2 The inference-node role

5. **A role on a server.** `inference` joins `run` and `build` (H04 decision 18; label `ever.role=inference`), set by
   `inference.nodes.enable`, by "Add inference node" (H04's bootstrap with the role preselected) or by the installer
   question (H35 flag `--inference=ask|yes|no`; H55 on a PC). A server with only this role takes no workload. **All
   accelerators of an inference node belong to Fire**: `resources.gpu` workloads (H05 decision 10a) are refused there.
6. **Hosts.** Linux first: H04's hosts with the agent's **binary** packaging (H04 decision 1; a container cannot
   install host services). Windows and macOS follow through an **inference-only agent build** (plan phase 1): link,
   facts, tasks, `fire.*`, `infer_relay`, self-update; no engine, `apply`, edge or mesh. On every OS the agent downloads
   Fire's signed release and runs **Fire's own installer** headless; One never packages Fire and never touches a driver.
7. **Install** is program `inference.node` (H02, one per node): `prepare` (the agent advertises `fire`, `infer.relay`,
   `node.reboot`; 20 GiB free) → `install` (`fire.install`: verify `release.json` and its minisign signature against
   `ONE_FIRE_RELEASE_KEYS`, then run `fire install --headless --yes --scope system --policy <auto|ask> --updates managed
   --reboot delegate --share-results <on|off> --attach-label one.installation=<id> --attach-label one.node=<server id>
   --admin-token-file <path> --events ndjson`) → `prepare_machine` (a Fire run of kind `prepare`: drivers, the engines
   its knowledge base picks for the machine class, a calibration benchmark; no model unless `baseline: auto`) →
   `report` → `ready`. Fire runs carry the H02 idempotency key; values travel in files, never in a command string (H04
   decision 4). Air-gapped installations serve the release from `/v1/instance/artefacts/*` (H35 decision 25).
8. **Adopt, never reinstall.** When `fire status --json` answers on the node, `install` becomes `adopt`: the agent sets
   Fire's `attachment` (controller, labels, policies) and keeps every model and engine. A version below One's minimum
   makes the node `degraded` (`fire_too_old`) and offers an upgrade. On a desktop Fire itself shows the consent; on a
   server it is the admin's `enable`. **Detach** deletes the attachment: Fire runs on, standalone.
9. **Policies** per node. `risky_steps`: `auto` (default on a server with only the inference role: drivers and reboots
   need no click) or `ask` (default with other roles, on a desktop, on the single PC): each
   privileged step becomes an approval item (`iap_`; `inference.nodes.approve|reject`; H17 event) and the run waits.
   `reboot` is always `delegate`: on `reboot_required` One drains the node (decision 35), waits for its maintenance
   window (H02 decision 9a; none before it first serves) and sends `node.reboot` (a new task command); the boot-id
   change resumes the run. `updates` is always `managed`.
10. **Upgrade and removal.** One pins a Fire version per installation channel (`stable`, `beta`, `edge`; H04 decision
    15) and a minimum per One release. `inference.fire.rollout` updates in waves (1 node, 10 %, the rest), draining
    each node first and halting when a wave is not `ready` in 10 minutes; a node may pin a version. A weekly `maintain`
    run in the window lets Fire apply the engine and driver updates its knowledge base asks for. `inference.nodes.
    disable` removes the role and detaches; `--purge` also runs `fire uninstall [--keep-models]`. Uninstalling the
    agent leaves Fire running (constitution III).
11. **Node states:** `joining` → `installing` → `preparing` → `ready` ⇄ `degraded`; `waiting_approval`, `waiting_reboot`,
    `draining`, `offline`, `detached`. `availability`: `always` or `intermittent` (default for desktops and
    battery-powered machines, from Fire's power-source fact; label `ever.inference.availability`).

### 3.3 The Fire node API v1 as One consumes it

12. **Home and versioning.** The contract is Fire's (an OpenAPI document); One vendors a pinned
    copy with its hash in `crates/fire-client`. Control plane `/fire/v1/*`, data plane `/v1/*`, both on loopback;
    additive inside v1. `status.api_version` must be 1; One calls an operation only when `status.api_features[]` lists
    its feature. The operations One needs ("add" = an operation Fire does not offer):

    | # | Operation | Semantics One relies on | Fire resource under `/fire/v1` (feature) |
    |---|---|---|---|
    | N1 | Identity | version, API version, features, knowledge-base revision, state, machine id, pending reboot | `GET /status` |
    | N2 | Capability report | decision 13 | `GET /machine`, `POST /machine:probe`, `GET /capabilities`, `/engines`, `/models` |
    | N3 | Fit | decision 14; a pure query that changes nothing | `POST /fit` (`fit@1`, add) |
    | N4 | Assignments | decision 15; desired state kept on the node | `PUT|GET|DELETE /assignments/{id}`, `POST …:load|unload|drain` (`assignments@1`, add) |
    | N5 | Lifecycle runs | install, prepare, maintain, retune or remove an engine or model as a run with `Idempotency-Key`, states, progress, resume after a crash or reboot | `POST|GET /runs`, `POST /runs/{id}:approve|cancel` (kinds `prepare`, `maintain`: add) |
    | N6 | Benchmarks | versioned profiles; per (artefact, engine, settings): load time, time to first token p50 and p95, tokens per second per concurrency step, peak memory; `verified` or `derived` | `POST|GET /benchmarks` |
    | N7 | Health and events | `model.ready`, `model.evicted`, `engine.crashed`, `accelerator.lost`, `thermal.throttled`, `oom`, `driver.changed`, `reboot_required`, `hardware.changed`, `store.low_space`, run progress | `GET /health`, `/ready`, `/events` (SSE) |
    | N8 | Telemetry | per assignment: in flight, queued, slots, tokens per second, time to first token, **loaded-seconds and busy-seconds**; per accelerator: utilisation, memory, temperature, power | `GET /metrics`, `GET /telemetry?cursor=` |
    | N9 | Front door | decision 16 | data plane `/v1/*` (`usage@1`, `admission@1`: add) |
    | N10 | Store | fetch an artefact by digest from a mirror address, resumable and verified, with progress; evict; pin | mirror setting, `GET /store`, `POST /store:fetch|evict|pin` (`store@1`, add) |
    | N11 | Journal | every plan, step, privileged action and undo point of a run | `GET /runs/{id}` |
    | N12 | Attachment, keys | controller name, opaque labels, policies; data-plane keys | `PUT|GET|DELETE /attachment`, `POST|DELETE /keys` |

13. **Capability report.** An immutable snapshot (`cap_`: document, hash, schema version, Fire's `profile_hash`) taken at
    `ready`, on `hardware.changed` or `driver.changed`, and daily: OS and virtualisation; CPU; memory; `accelerators[]`
    (vendor, model, memory total and usable, driver and runtime versions, back-ends, unified-memory flag, limits);
    model store (free space, read throughput); downlink; power source; engines (managed or adopted); model files.
    One derives `acc_` and `eng_` rows and decision 21's labels from it and never edits it. The schema reserves
    `attestation`, `reliability` and `owner_ref` for community nodes.
14. **Fit.** `fit(node, models[] { model, artefact: auto | digest, context_tokens, slots, intent, quality_floor })`
    answers per model, given the node's current assignments: `fits` (`yes`, `with_eviction { assignments[] }`, `no {
    reason }`), the engine and artefact it would use, the memory split, estimated tokens per second (a range), time to
    first token and load time, each with its evidence (`measured_here`, `measured_same_hardware`, `derived`), and what
    must be downloaded or installed first. Answers are cached per (node, `profile_hash`, knowledge-base revision,
    assignment generation, request hash) for 24 h. Fit is the scheduler's only source for "what can run where".
15. **Assignments.** One declares `{ id, model, artefact, context_tokens, slots, priority, residency: always | on_demand
    { idle_unload_seconds }, pinned, labels }`; Fire converges and reports `planned → fetching → installing → loading →
    warming → ready ⇄ unloaded → draining → removed`, or `failed { reason }`; each transition is an event. `PUT` is
    idempotent by id. Assignments are files on the node, so a rebooted or offline node serves them without One.
    Eviction among `on_demand` assignments is Fire's (lowest priority, then least recently used); `pinned` never.
16. **Front door guarantees** (each a conformance test): one listener serves every loaded model, chosen by the
    assignment id as the `model` name; the routes of spec 017's wire `openai` always; its wire `anthropic`
    (`/v1/messages`) and `/v1/responses` only where the backend serves them natively, advertised per
    assignment as `wires[]` (One never translates: a request reaches only replicas that speak its wire); **usage on
    every response** (the wire's `usage` object, also in a stream's last chunk; header `X-Fire-Usage` where the wire
    has none: images, audio seconds, characters); admission per assignment (`429`, `Retry-After`, a queue-length
    header); headers with artefact digest, engine, queue and load time; stable error shapes.
17. **Authentication on the node.** Fire's admin token is created by the agent at install, lives in a root-only file
    and never leaves the node: One's control calls are `fire.call` commands over the H04 link, limited to an allow-list
    of `/fire/v1` routes. The agent mints a Fire data-plane key, keeps it in a root-only file and rotates it daily with
    two slots; in managed mode Fire's data plane accepts only that key. Fire holds no One credential, opens no
    connection to One and sees no One term: One's ids ride only in `attachment.labels`.
18. **The data path** is the gateway → the agent's `infer_relay` → Fire on loopback; no app reaches a node, so keys,
    budgets, meters and kill switches cannot be bypassed. Modes, chosen per node and shown: `local` (same host: a Unix
    socket); `direct` (the relay listens on port 7421 with mutual TLS, H04 decision 8a's node certificate and One's
    installation certificate pinned at enrolment; used when One's probe reaches the node; the firewall admits only
    One's addresses, H30); `link` (the default, works behind NAT: agent and gateway replica both dial
    `/rt/inference/{node}` and meet on the replica the path hash picks, H18 decision 4's rendezvous; streams are
    multiplexed with H18's `open`/`data`/`close` frames, at most 256 per node).
19. **`fire-fake` and conformance.** `fire-fake` serves the whole node API and front door in memory from hardware
    profiles (CPU-only laptop, one 12 GiB accelerator, two 24 GiB, unified memory, a degraded node) with scripted load
    times, failures, evictions, reboots and usage. `fire-conformance` runs one scenario set against `fire-fake` in
    One's CI and against a real `fire` binary in Fire's CI and One's nightly (CPU-only): negotiation, report schema, fit
    determinism, the assignment state machine and idempotency, resume after a restart, usage on every response,
    admission, store fetch from a corrupted mirror, event order. One's CI never needs an accelerator.

### 3.4 Fleet view and objects

20. **Objects.** An **inference node** is a facet of the server (`p_inference.nodes`: decision 11's state, policies, Fire
    version, data-path mode, current report), never a second node object. Reports (`cap_`) are immutable; accelerators
    (`acc_`) and engines (`eng_`; `origin` `managed` or `adopted`) are rows derived from the current report. A model
    (`mdl_`) has artefacts (`mda_`: format, quantisation, size, digest, sources, gated). A cache entry (`mce_`) has a
    location (`installation` or a node) and states `absent → fetching → ready → evicting`. Deployments and endpoints
    are H01 resources (`res_`) with runtime rows here and conditions `Unplaceable`, `Degraded`, `Cold`, `Bursting`. A
    replica (`inr_`) is one per (deployment, node), in decision 15's states plus `offline`. Benchmark results (`bch_`)
    and accelerator time per replica and hour are kept here; keys (`ink_`), routes and usage records are the
    gateway's (§3.8). Tables: plan §1.
21. **Labels and capability keys.** System labels on an inference node, from its report: `ever.accel.vendor`,
    `ever.accel.count`, `ever.accel.memory_gib` (largest device), `ever.accel.class` (a normalised key such as `a-24g`),
    `ever.inference.availability`, `ever.fire.version`. H03 capability keys (additive to decision 7a): `accelerators[]
    { class, count, memory_mib }` and `inference { api, modalities[], wires[] }`, on `inference-fleet` and `kubernetes`.
22. **Fleet view.** Per node: hardware, drivers, temperature and power, memory in use, loaded models with tokens per
    second and slots, pending reboot or approval, Fire and knowledge-base versions, data-path mode, the journal of
    Fire runs. The benchmark store keeps every result with history and feeds routing weights and the catalog's speed
    column; it is the data a later verification of third-party nodes would use.

### 3.5 Model catalog and distribution

23. **Sources.** (a) `kb`: the model section of Fire's knowledge base, read from `catalog/models.v1.json` inside each
    signed bundle of the installation's channel (signature checked against `ONE_FIRE_KB_KEYS`; `inference.catalog.sync`
    daily and on demand), so new models arrive without a One release. (b) `operator`: an admin adds a model by
    reference (hub id or URL, digest, licence, modalities). (c) `bundle`: air-gapped installations read (a) from H35's
    bundle. An entry carries name, family, licence, modalities, context window, capabilities (tools, structured output,
    vision, reasoning), artefacts and optionally `runtimes.container` (decision 58). A workspace sets `models.allow`:
    `all`, `verified` (default: `kb` entries) or a list.
24. **Licences and gating.** Every entry has a licence id and a class from `crates/contracts/licences` (H14 decisions
    8–9, as H22 applies them): a restricted class deploys on the workspace's own nodes after one `licence_ack` and is
    refused on Ever-managed capacity. A **gated** artefact needs a hub credential given as an H09 reference; One uses
    it only to fill the cache.
25. **One download per installation.** The cache is content-addressed in the installation's `storage` provider
    (`storage-fs`, `storage-s3`; H34's store when present) under `models/sha256/<digest>`; `inference.cache.ingest`
    downloads with ranged, resumable requests through `crates/outbound` and verifies the digest. `cache.mode:
    node-local` (the single-machine default) keeps no second copy: the node's store is the cache.
26. **Nodes fetch from One.** Fire's mirror address is the agent's loopback mirror; the agent fetches
    `/v1/inference/cache/blobs/<digest>` over its own outbound connection with the node certificate (ranged), or
    follows a presigned redirect when the store can sign one. Fire verifies the digest again. A node fetches from the
    origin only when the installation sets `cache.allow_origin` (default off).
27. **Pre-pull.** A deployment's `warm_standby: k` keeps `k` more nodes disk-warm (`inference.models.prepull` by hand),
    so scaling out there costs a load, not a download.
28. **Mirroring.** `ever-one inference models export <model…> --to <dir>` writes blobs and an index; `… import <dir>`
    fills the cache of an installation with no internet. The layout is One's own (Q-H46-12).
29. **Garbage collection and disk budgets.** Over `cache.max_gib`, entries no deployment, pin or pre-pull has referenced
    for 30 days are deleted, least recently used first. Each node has `disk_budget_gib` (default: 80 % of the store's
    volume minus 20 GiB): One evicts artefacts no assignment, standby or pin needs and refuses a placement that would
    exceed it. Files of an adopted engine are never evicted by One.

### 3.6 Deployments and scheduling

30. **`inference-deployment` spec:** `model`; `artifact: auto | <digest>`; `intent` (`fastest` … `smartest`, default
    `balanced`; used with `auto`); `quality_floor`; `context_tokens`; `slots` (`auto` = Fire's choice); `replicas`
    (default 1) or `autoscale` (H38's object); `placement { target, node_selector, spread: zone | none,
    allow_intermittent }`; `priority` (0–1,000, default 500); `pinned`; `residency` (`always` | `on_demand {
    idle_unload_seconds: 900 }`); `warm_standby`; `tenancy: dedicated` (`shared` is reserved); on Kubernetes
    targets `resources { accelerators, accelerator_class, memory_mib }`.
31. **The scheduler** is a pure library (`crates/model-scheduler`, H26 decision 5's pattern): `place(snapshot, request)
    -> Decision`. **Filters:** node `ready` and not draining; scope and offer (H03 decision 9); labels; modality;
    availability (an `intermittent` node only with `allow_intermittent`, or beside a replica on an `always` node);
    licence and trust domain; disk budget; fit not `no`; `with_eviction` only when every victim has a lower priority
    and is not pinned; one replica per node. **Scores** (higher wins): speed (40 × estimated tokens per second ÷ the
    best candidate's), locality (+30 artefact on the node, +10 engine installed), evidence (+10 `measured_here`, +5
    `measured_same_hardware`), packing (up to 20: accelerator memory used after placement; `binpack` default, or
    `spread`), −25 with eviction, −30 intermittent, −40 per replica of the deployment in the same zone; ties by
    `sha256(deployment ‖ node)`. Each decision stores its candidates and reasons ("Why this node?"). The program
    gathers missing fit answers first, so `place` never calls a node.
32. **Replicas.** Program `inference.deployment` (reconcile per deployment): `resolve` (entry, licence, allow-list) →
    `fits` → `place` → `distribute` (cache ingest, node fetch) → `assign` → `settle` → `wait`. Nodes may run different
    artefacts of one model: replicas are equivalent only inside the deployment's `quality_floor`, and each records what
    it runs. A new release replaces replicas one at a time, the new one `ready` first.
33. **Model swapping on small nodes.** `on_demand` deployments may be assigned beyond what fits together; Fire keeps the
    most recently used loaded. The router prefers a loaded replica; a request for an unloaded one is a wake (decision
    37). On a single machine this is the only scale to zero.
34. **Priorities and preemption.** A placement may evict only lower-priority, unpinned assignments; they become
    `unloaded`, never unassigned. One sets priorities and pins; the node evicts. A replica with requests in flight is
    drained before it is preempted.
35. **Drain and node loss.** Draining a node (H26 drain, Fire upgrade, reboot, `disable`) places replacements first
    where capacity exists, then drains each replica (no new requests; in flight up to 300 s). A lost node's replicas
    are `offline` at once, are placed elsewhere after 5 minutes (`always`) or 30 minutes (`intermittent`), and are
    reconciled with the node's own assignments when it returns.
36. **Autoscaling** uses H38 unchanged. Kind `inference-deployment` registers `scaling { autoscale, sleep: Allowed,
    pausable }`; the plugin registers scaler kind **`inference`** in `Scalers` with signals `load` (in flight plus
    queued; the default), `queue_depth`, `tokens_in_flight`, `ttft_p95_ms`. The default policy is one `external` target
    on `@inference` with `value` = the replica's slots: never accelerator utilisation, which reads 100 % for one stream
    and for twenty. `inference-fleet` implements `scale`, `wake`, `sleep` and reports `scale_signals: [external]`,
    `scale_to_zero: true`; overrides, pause, holds, quotas and history are H38's.
37. **Scale to zero is unload, with the request held.** At zero (H38's loop; `idle.after_seconds` 900 by default for
    this kind) every replica stays assigned and `unloaded`: disk-warm. A request that finds no ready replica calls
    `ScaleSignals::wake_request` (reason `Demand`); the loop calls `wake` and One sends `:load` to the best standby. Per
    route, `on_cold`: `hold` (default: up to `hold_seconds` 120, range 1–900; a streaming request gets `200` after 5 s
    and an SSE comment every 10 s, and a failed hold ends the stream with a wire-shaped error; any other request gets
    `503`, `Retry-After`, `X-Ever-Wake-Result: timeout` while the load continues), `burst` (decision 42) or `fail` (`503`
    at once). Every wake is an H38 wake record. `min ≥ 1` and `warm_standby` are the warm pools.

### 3.7 Endpoints and routing

38. **`inference-endpoint` spec:** `exposure` (`public`: a generated host and custom domains through H06; `internal`:
    One's API host and bindings only); `auth` (`keys`, or `identity`: an H30 workload identity token with audience
    `ever-inference`); `routes[]`; default limits for its keys. **Request formats in v1:** chat (`/v1/chat/completions`,
    `/v1/completions`, `/v1/messages`, `/v1/responses`), embeddings (`/v1/embeddings`), rerank (`/v1/rerank`), images
    (`/v1/images/generations`), audio (`/v1/audio/transcriptions`, `/v1/audio/speech`), `GET /v1/models`. Not in v1:
    video, realtime sessions, image edits, translations, a batch API. Base URL `https://<host>/v1`, or
    `https://<api>/v1/inference-gateway/api/v1` on any installation.
39. **Routes.** `{ alias (the `model` string callers send), targets[] { fleet: <deployment> | vendor: <provider>/<model> |
    endpoint: <other>, weight }, strategy: priority | weighted, affinity: off | session | prefix, fallback_on[]: error |
    overflow | cold | ttfb, on_cold, hold_seconds, queue_ms, ttfb_ms, data_policy: local_only | vendors }`. A route
    created with a deployment has one `fleet` target and `local_only`. Inside spec 017 a fleet target is a model
    provider of **kind `fleet`** (model id `fleet/<deployment>`), so the policy intersection, budgets, caps, kill
    switches and usage rows apply unchanged and one key reaches fleet and vendors.
40. **Choosing a replica** (`FleetTargets::pick`). Candidates: `ready` replicas on healthy nodes that speak the request's
    wire. Two are drawn with probability proportional to benchmarked tokens per second; the lower `load = (in flight +
    queued) ÷ slots` wins. With `affinity`, the replica that rendezvous hashing of the key id and the session key
    prefers (`X-Ever-Session`, else the wire's user field; `prefix`: a hash of the first 1,024 bytes of the leading
    messages) wins instead, unless its load exceeds the other's by more than `affinity_slack` (default 0.25). Load is
    the gateway replica's own count plus Fire's `fire.load` frames (every 2 s while changing).
41. **Admission, retries, timeouts, streaming.** When every candidate is full the gateway queues per deployment
    (`queue_ms` 10,000; at most 4 × total slots), `interactive` keys before `batch`, then answers `429` with
    `Retry-After`, or moves on when `overflow` is a fallback condition. Before the first byte only: a connect error,
    `429` or `5xx` retries once on another replica, then goes to the next target (at most 2 target hops, spec 017
    decision 9). Connect 2 s (`direct`) or 5 s (`link`); first byte `ttfb_ms` 60,000; stream gap 120 s; total 3,600 s. A
    stream is never moved. A replica leaves routing within 2 s of a Fire event, for 30 s (doubling to 5 minutes) after
    three failures in a row, and at once when its node's link is `suspect` (H04: 15 s).
42. **Failover and burst.** Vendor targets are used only when the route lists them and its `data_policy` is `vendors`,
    so failover to a vendor is opt-in by construction. `on_cold: burst` sends a request that finds no ready
    replica to the next target at once and wakes the deployment in the background; the answer carries `X-Ever-Burst:
    1`. A fallback target must speak the request's wire.
43. **Trace headers** on every answer: `X-Ever-Route`, `X-Ever-Target`, `X-Ever-Replica`, `X-Ever-Queue-Ms`,
    `X-Ever-Load-Ms`, beside spec 017's cost header and closing SSE comment.

### 3.8 Spec 017 v1: "gateway for apps" (the addition this spec builds)

44. **Keys.** `p_inference_gateway.keys`: owner (`workspace`, `project`, `environment`, `resource`, `user`, `agent`),
    SHA-256 of the value (`clk_` + 32 random bytes, shown once), allowed endpoints and aliases, limits, budgets, class
    (`interactive`, `batch`), expiry, labels. A workspace is gateway tenant `ws:<workspace id>` of the reserved caller
    `one`; a key takes the instance's place in spec 017 decision 6's intersection (platform → workspace → route → key;
    a lower layer only removes). Rotation keeps the old value 24 h. The `inference` binding (H44's reserved kind) mints
    a `resource` key and injects `<NAME>_BASE_URL` and `<NAME>_API_KEY` through H09.
45. **A public listener.** The key-authenticated router is mounted at `/v1/inference-gateway/api/` on the main API
    listener and, when `ONE_INFERENCE_PUBLIC_BIND` is set, on its own listener to which H06 routes endpoint hosts (no
    client certificate; body limit 32 MiB; decision 41's timeouts). The instance listener is unchanged.
46. **Limits and budgets** per key and per workspace: requests per minute; **tokens per minute** (a bucket charged with
    input tokens plus `max_tokens`, or request bytes ÷ 4 without it, settled after the answer); in flight; budgets in
    USD per day and month and in tokens per day (own hardware costs zero, so the token budget is what binds there). A
    budget is reserved before the call and settled after. Counters are Postgres rows; each replica leases one second
    of a bucket, so overshoot is at most one second per replica. Refusals: `429` with `Retry-After`.
47. **More routes and units.** Embeddings, rerank, images and audio are forwarded like chat (pass-through; same wire on
    fallback). `usage` and `usage_hourly` gain `key_id`, `endpoint_id`, `route`, `target_kind`, `deployment_id`,
    `replica_id`, `node_id`, `artifact_digest`, `queue_ms`, `ttft_ms`, the units `images`, `audio_seconds`, `characters`,
    and `cost_basis`; rows stay metadata only.
48. **Prices.** `prices` gains `cost_basis`: `vendor_list` (the existing rows), `own_hardware` (an explicit zero,
    written when a fleet target is created), `fleet_rate` (reserved for shared capacity). "An unpriced model is
    unroutable" stays true: the zero is a row, never an omission.
49. **Slots, kill switches, the rest.** `FleetTargets` (filled by `inference`): `resolve`, `pick`, `report`, `wake`.
    `GatewayAdmin` (filled by `inference-gateway`): keys, routes, limits, usage queries, kills. Kill scopes gain
    `workspace`, `key`, `endpoint`, `deployment`, `node`. A workspace's own vendor key is an H09 reference on a workspace
    provider entry. Capture, an exact-match cache and guardrail hooks are left to a later spec.

### 3.9 Meters and billing (handed to H24)

50. **Time meters.** `AcceleratorSeconds` (`accelerator_seconds`): a span per replica on **Ever-managed** inference
    capacity, class = accelerator class × count, open from `loading` to `unloaded` (load time is billed, download is
    not), at cost from the rate card. A replica on a node the workspace rents whole pays through that node's
    `NodeMinutes` and opens no span. Own nodes cost nothing beyond the existing `ByoServerMinutes`.
51. **Tokens are a reported unit, not a price basis** (constitution III). `InferenceTokens` (`inference_tokens`: input,
    output, cached; per model) is recorded for every call. Vendor targets stay at cost through spec 017 and
    `AiCostMicroUsd`; fleet targets on own or dedicated capacity are priced at zero, and the row says so.
52. **Usage and quotas.** `inference.usage` answers per key, model, deployment, endpoint and day; loaded and busy
    seconds per replica come from Fire's counters. Quotas (through `Quotas`): `inference.nodes`, `inference.deployments`,
    `inference.replicas`, `inference.endpoints`, `inference.keys`, `inference.cache_gib`.

### 3.10 Mixed and small fleets, offline operation, privacy

53. **CPU-only nodes** are inference nodes like any other (zero accelerators; Fire's fit decides). **Nodes behind NAT**
    use the `link` path. **Laptops** are `intermittent` (decisions 11, 31, 35).
54. **One PC running One and Fire** (H55 owns the installer, local names and the low-resource profile). H46 gives it
    `inference.nodes.enable { server: local }` with `risky_steps: ask`, the `local` data path, `cache.mode: node-local` and
    swap-only scale to zero. Fire's desktop view stays the owner's view of the machine.
55. **Offline.** A node cut off from One keeps its assignments and loaded models; usage and telemetry are read from
    Fire's cursor on reconnect. An installation with no internet uses the bundle catalog and imported models.
56. **Privacy.** Prompts and outputs pass through the gateway in memory and go to the chosen target only; a route
    reaches a vendor only by decision 42. One stores no body (spec 017 decision 19). From a node One stores reports,
    benchmark results, counters, health events and run journals (step names and results, no file contents).
57. **Benchmark sharing with the knowledge base** follows Fire's rule (shared by default, opt-out):
    installation setting `share_benchmarks`, default on, shown with the exact payload when the first node is added;
    forced off when `updates.check=off` (air-gapped, H35 decision 24).

### 3.11 Kubernetes targets (no Fire in v1)

58. **Mapping** (`serving-k8s`). A catalog entry or the operator supplies `runtimes.container { image@digest, args
    template, port, health, wires[], metrics map }`: data, so One still names no engine. A deployment renders a
    `StatefulSet` (one volume claim per replica for model files, filled by an init container from the cache), a
    `Service`, label `one.ever.co/inference-deployment` and `resources.limits[<accelerator resource>]`. The target
    reports `accelerators[]` from its nodes' extended resources (device plugins are H28 add-ons). The cluster agent
    runs `infer_relay` for the data path.
59. **What is lost without Fire:** no fit answer (the operator declares resources; One checks node allocatable only), no
    benchmarks (equal weights; the autoscaling target is the declared `slots`), no engine choice or tuning, no swapping
    (a replica is loaded or absent; a wake is a pod start), no driver management, telemetry only through the declared
    metrics map, and usage only when the image returns it (probed at deploy; refused otherwise).

### 3.12 Security

60. **Who may deploy.** `inference:deploy` on the environment, inside `models.allow`; a custom model, a node or a policy
    needs `inference:manage`. Fire is a host-privileged add-on: enabling the role on a `byo` server needs an admin's
    acknowledgement once per workspace; on platform targets only Ever-built Fire releases run (H30).
61. **Provenance.** Artefacts are pinned by SHA-256 in the catalog and verified at ingest and again by Fire. An
    `operator` entry without a digest is pinned at first download and marked `unverified` until an admin confirms it.
    Formats the catalog marks `unsafe` (they can run code on load) are refused unless an admin sets
    `allow_unsafe_formats` (audited). Engines and drivers are Fire's signed recipes; One verifies only Fire's release
    and bundle signatures.
62. **Tenants on shared accelerators.** v1 has dedicated deployments only: a platform inference node is offered to one
    workspace at a time (trust domain `customer-dedicated`) and `customer-shared` is refused. Affinity hashes include
    the key id, so no context cache is shared across keys. Shared capacity is later and "Ever cloud only".
63. **Secrets.** Key values are hashes in the gateway; bound keys are sealed by the workspace's secrets backend (H09) and
    rotate every 30 days with redeploy-on-change. The Fire admin token and data key never leave the node.

### 3.13 Surfaces (constitution IX)

64. **Actions** (each also REST, CLI, MCP): `inference.nodes.list|get|enable|disable|detach|drain|probe|bench|approve|
    reject|set_policy|journal`, `inference.fire.versions|rollout`, `inference.models.list|get|add|remove|fit|prepull|
    import|export|ack_licence`, `inference.cache.status|gc|pin`, `inference.keys.list|create|rotate|revoke`,
    `inference.usage`, `inference.kill|unkill`; deployments and endpoints are created and edited with `resources.*` (one
    writer of a spec), plus `inference.deployments.status|explain|load|unload` and `inference.endpoints.status|test`.
    **REST** `/v1/inference/{nodes,fire,models,cache,deployments,endpoints,keys,usage,kills}/…`. **CLI** `ever-one
    inference nodes|models|cache|deployments|endpoints|keys|usage …`. **MCP** tools for each (`destructiveHint` on
    `disable --purge`, `detach`, `remove`, `revoke`, `kill`). **Permissions:** `inference:read`, `inference:use` (a
    personal key, the playground), `inference:write` (endpoints, keys), `inference:deploy`, `inference:manage`.
    **Topic** `inference:<workspace>`: `id, kind, node_id, deployment_id, replica_id, state, at`. Actions write state and
    signal programs; none calls a node (H02 decision 10a).
65. **Console** (`packages/plugins/inference`, in the AI nav area): **Inference** (tabs Endpoints,
    Deployments, Models with "speed on your nodes", Keys, Usage; a playground) and **Inference nodes** (the fleet view;
    a node page with hardware, engines, loaded models, benchmarks, journal, approvals, data-path mode); `resourceTabs`
    for both kinds (Replicas with "Why this node?", Scaling from H38, Routes); H22's catalog shows Fire as a node
    add-on card that opens "Add inference node".

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/serving` | T1 | new: `ModelHost`, `ModelHosts`; report, fit, assignment, benchmark, event and load types; slots `ServingEvents`, `FleetTargets`, `GatewayAdmin`; conformance kit |
| `crates/fire-client` | T2 | new: typed client of the pinned Fire node API document; the version and feature table |
| `crates/fire-fake`, `crates/fire-conformance` | T6 | new: the fake node (library and binary) and the suite |
| `crates/model-scheduler` | T2 | new: the pure placement library and its explanation type |
| `crates/plugins/inference` | T4 | new: `p_inference`, programs, consumers, scaler kind, resource kinds, the `inference-fleet` adapter, the replica picker, actions, HTTP surface, topic |
| `crates/plugins/serving-fire`, `serving-k8s`, `serving-fake` | T4 | new: the three providers |
| `crates/plugins/inference-gateway` | T4 | spec 017 v1 (§3.8): keys, routes, limits, public router, new routes, provider kind `fleet`, columns, slots |
| `crates/contracts/node-proto` | T1 | commands `fire.install|adopt|update|uninstall|detach|status|call|events`, `infer.relay.apply`, `node.reboot`; frame `fire.load`; `hello` items `fire`, `infer.relay`, `node.reboot` |
| `crates/runner-agent` | T2 | modules `fire`, `infer_relay` (relay, tunnel, mirror); build profile `inference-only` (Windows, macOS) |
| `crates/contracts/deploy`, `crates/contracts/resources`, `crates/contracts/metrics` | T1 | target kind and capability keys; two kind schemas; the series of plan §4 |
| `crates/k8s-render`, `crates/plugins/kubernetes` | T2 / T4 | the engine workload of decision 58; `accelerators[]` discovery |
| `crates/server` | T5 | CLI `ever-one inference`; `ONE_INFERENCE_PUBLIC_BIND`; `loadtest inference` |
| `packages/plugins/inference` | — | the two console areas, resource tabs, the playground |

## 5. Surfaces

See decisions 64 and 65. Lists are keyset-paginated; the fleet view and graphs read H16's store and the topic.

## 6. Acceptance criteria

- **A-H46-1** Additive: with the plugin off, the suites of spec 017 and H04 pass unchanged; an agent without `fire` is
  never sent a `fire.*` command; a server with only the `inference` role gets no workload.
- **A-H46-2** `inference.node` on `fire-fake` reaches `ready`; a crash at every step resumes; a tampered release is
  refused; no value appears in a command string.
- **A-H46-3** Adopt keeps every model file and engine (inventory diff); detach leaves Fire serving standalone; `disable`
  without `--purge` removes nothing on the host.
- **A-H46-4** `ask` creates one approval per privileged step and the run waits; `auto` creates none. A `reboot_required`
  drains first, waits for the window, reboots once, and the run finishes.
- **A-H46-5** `fire-conformance` passes on `fire-fake` and, nightly, on a real `fire` binary (CPU-only); a Fire without
  `fit@1` makes the node `degraded` with the missing feature named.
- **A-H46-6** No engine name exists in `inference`, `serving-*` or `model-scheduler` (the scan fails on a planted one); an
  engine `kind` never seen before is placed, served and shown.
- **A-H46-7** The fleet view shows every field of decision 22 for the five fake profiles; a new report supersedes the
  old one and updates labels within one event.
- **A-H46-8** Catalog sync reads a signed bundle and refuses a tampered one and an older revision; `models.allow`
  filters; a restricted licence needs its acknowledgement and is refused on managed capacity.
- **A-H46-9** One download serves three nodes (origin request count 1); a killed transfer resumes; a corrupted blob is
  refused at ingest and at the node; a gated model's credential never reaches a node (planted secret).
- **A-H46-10** Garbage collection never deletes a referenced, pinned or adopted file; a placement over a node's disk
  budget is refused with the numbers; export then import reproduces the cache with no internet.
- **A-H46-11** `place` equals a brute-force reference over 5,000 generated fleets; each filter of decision 31 has a
  refusing case and a control; scenario 3 names every node's reason.
- **A-H46-12** Scenario 5: the swap serves both models; a pinned or higher-priority assignment is never evicted.
- **A-H46-13** Drain moves replicas with zero failed requests; a lost `always` node is replaced after 5 minutes, an
  `intermittent` one after 30; a returning node's assignments are reconciled without a reload.
- **A-H46-14** With the default policy a load of 3 × slots gives 3 replicas and returns to `min`; utilisation is never
  read; override, pause and holds behave as in H38.
- **A-H46-15** Scenario 4: zero errors over 100 sleep and wake cycles; 50 simultaneous first requests cause one load;
  each `on_cold` mode answers as decision 37 says; every wake has a record.
- **A-H46-16** Each v1 request format passes byte-identical through the gateway to `fire-fake` and back, streamed and
  not; two unchanged client libraries (one per wire) work against an endpoint.
- **A-H46-17** The picker spreads load in proportion to benchmarked speed (± 10 % over 10,000 requests); with `affinity`,
  95 % of a session's requests reach one replica at equal load and move when the slack is exceeded.
- **A-H46-18** Queue, `429`, the single replica retry, the two-hop limit, each timeout and the three ejection rules
  behave as decision 41 says; no stream is moved (control: a failure before the first byte is retried).
- **A-H46-19** A `local_only` route never reaches a vendor in any failure (a planted vendor target); `burst` answers from
  the vendor while the model loads, then returns to the fleet; a fallback never changes wire.
- **A-H46-20** A wrong, expired, revoked or out-of-scope key is `401` or `403`; only hashes are at rest; the rotation
  overlap works; the binding injects a working key; an identity token with the audience is accepted.
- **A-H46-21** Request, token and in-flight limits refuse with `429`; overshoot with three replicas stays inside one
  second per replica; a token budget stops an own-hardware key; each new kill scope stops only its scope.
- **A-H46-22** A span is open exactly from `loading` to `unloaded` on managed capacity, never on own nodes or on a node
  billed by `NodeMinutes`; every fleet call has a usage row with `cost_basis: own_hardware` and cost 0.
- **A-H46-23** `local`, `direct` and `link` each carry a streamed answer; with three One replicas a request on any
  replica reaches a `link` node; a peer that is not One is refused at the relay; no body is stored or logged.
- **A-H46-24** Kubernetes: the golden `StatefulSet` of decision 58; a deployment answers on `kube-sandbox`; an image that
  returns no usage is refused; decision 59's limits appear as conditions, not as silent gaps.
- **A-H46-25** `ever-one loadtest inference`: ≤ 2 ms p99 added by the gateway and picker at 500 requests per second on
  `local`; 1,000 held requests released in order. Every action answers on REST, CLI and MCP.

## 7. What Ever Fire provides

H46 builds and tests every part against `fire-fake`, so no Ever One change waits on Ever Fire. The real path needs these
Ever Fire deliverables:

| # | Deliverable |
|---|---|
| FD1 | The node API document with `api_version` and `api_features[]`; `status`, `machine`, `capabilities`, `engines`, `models`, `events` |
| FD2 | Headless system-scope install with `--policy`, `--updates managed`, `--reboot delegate`, NDJSON progress, typed exit codes; run kinds `prepare`, `maintain`; `uninstall --keep-models` |
| FD3 | Attachment and adoption; detach leaves standalone; in managed mode the data plane accepts only the controller's key |
| FD4 | Signed releases for six targets (`release.json`, minisign); signed installers on Windows and macOS |
| FD5 | `fit@1` |
| FD6 | `assignments@1`: residency, priority, pinning, the state machine, persistence |
| FD7 | `store@1` and the mirror address |
| FD8 | Benchmarks with versioned profiles and `verified` or `derived` |
| FD9 | Telemetry: the series of plan §4, the cursor feed, loaded and busy seconds per assignment |
| FD10 | Front door: `usage@1`, `admission@1`, response headers, `wires[]` per assignment |
| FD11 | `catalog/models.v1.json` in every signed bundle, with `runtimes.container` and `unsafe` |
| FD12 | `--share-results on|off`; Ever Fire's fake-controller suite runs `fire-conformance` |

An installation pins Ever Fire's release key and the two knowledge-base keys in its release configuration, and sets
rate-card rows per accelerator class before it sells dedicated deployments.

## 8. Not in this spec

Batch and asynchronous inference; fine-tuning and adapters; community nodes, verification ladders and payouts; shared
per-token capacity and its prices ("Ever cloud only", later); stopping or creating rented accelerator machines on demand
(H27 with H26 decision 14); snapshots of a loaded engine; Fire-to-Fire pairing (a Fire feature); video and realtime
routes; capture, response cache and guardrails; the hosted setup brain for Fire (capacity is a staff decision; v1 keys
and limits make it possible); sandboxes (H45); the operator that consumes an endpoint (H52); the desktop installer
(H55); device plugins as cluster add-ons (H28); splitting a node's accelerators between Fire and containers.

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H46-1 | Where the Fire node API contract lives | With Fire; One pins a copy and carries the client, `fire-fake` and the suite. |
| Q-H46-2 | Fire on inference nodes | Mandatory on nodes; Kubernetes targets run an engine workload without it in v1. |
| Q-H46-3 | Dedicated deployments or shared per-token capacity | Dedicated; `tenancy: shared` and `fleet_rate` are reserved. |
| Q-H46-4 | Vendor burst during a cold start | Opt-in per route (`on_cold: burst` with `data_policy: vendors`). |
| Q-H46-5 | Community nodes | Not planned; the report reserves the fields. |
| Q-H46-6 | How the work is split | One spec in four groups of phases; spec 017's public gateway is built before group D. |
| Q-H46-7 | Reaching Fire over a mesh address | Not in v1: the agent's relay fronts Fire on loopback in every mode, so Fire needs no One identity. |
| Q-H46-8 | Who owns keys and routes: this plugin or the gateway | The gateway stores and enforces them; `inference` is the only surface (slot `GatewayAdmin`). |
| Q-H46-9 | Default risky-step policy | `auto` on servers with only the inference role; `ask` everywhere else. |
| Q-H46-10 | Benchmark sharing from One-managed nodes | On by default with a preview and a switch; off when air-gapped. |
| Q-H46-11 | Accelerators for containers on an inference node | Refused in v1: every device belongs to Fire. |
| Q-H46-12 | A standard packaging format for models in the cache | One's directory layout; no reader for models as OCI artefacts in v1. |
| Q-H46-13 | Default idle unload and hold | 900 s; hold 120 s, at most 900 s. |
| Q-H46-14 | Load time on managed capacity | Billed (the accelerator is taken); the download is not. |
| Q-H46-15 | Windows and macOS nodes | Phase 3, after Linux; they need Fire's signed installers. |

## 10. Constitution check

I (one plugin; `serving` has two real providers and a fake; the node API has `fire-fake` and a suite; slots, no sibling
edges) ✓ · II (`minisign-verify`, MIT; Fire is Apache-2.0 and is driven as a program, never linked; engines are operated
by Fire and carry licence labels) ✓ · III (addresses and metadata only, no body stored; billing by time, tokens at cost
or zero; detach and uninstall leave the user's models) ✓ · IV (every state change through the outbox) ✓ · V (A-H46-25)
✓ · VI ✓ · VII (a control for every refusal) ✓ · VIII (Postgres and a directory are enough; no service of ours is
needed; sharing can be switched off) ✓ · IX (decision 64) ✓ · X (spec 017 v0 is extended, not replaced) ✓ · XII ✓ · XIII ✓.

## 11. Additions to other specs

| Spec | What is added (additive, with defaults) |
|---|---|
| **Spec 017** | **v1 "gateway for apps", built by this spec (plan phase 4)** (decisions 44–49): tables `keys`, `routes`, `rate_windows`; the public router and `ONE_INFERENCE_PUBLIC_BIND`; routes for embeddings, rerank, images, audio; provider kind `fleet` from slot `FleetTargets`; `cost_basis` on prices and usage; the usage columns of decision 47; five kill scopes; slot `GatewayAdmin`; its docs page. v0 behaviour for instances is unchanged |
| H01 | kinds `inference-deployment`, `inference-endpoint` (registered by the plugin); manifest v2 accepts both |
| H03 | target kind `inference-fleet`; capability keys `accelerators[]`, `inference {}`; `gpu` is false on an inference node |
| H04 | role `inference`, with binary packaging required; the `node-proto` additions of §4; task command `node.reboot`; an **inference-only agent build for Windows and macOS** (service packaging, self-update, state outside virtualised application data, `doctor` profile `inference`), which answers Q-H04-4; a power-source fact; accelerator facts come from Fire, not from the agent |
| H05, H26, H31 | one accelerator inventory: devices on an inference node are held by Fire; allocatable memory on a node with both roles subtracts Fire's reservation; a node drain calls the inference drain hook |
| H06 | endpoint hosts routed to the public inference listener; the timeouts of decision 41 |
| H07, H28 | `accelerators[]` discovery; the engine workload of decision 58; device plugins as add-ons (H28) |
| H09, H44 | binding kind `inference` (access `call`); derived variables `<NAME>_BASE_URL`, `<NAME>_API_KEY`; hub credentials by reference |
| H16, H17 | the series and labels of plan §4; event category `inference` (node, approval, deployment, replica, cache and key events) |
| H22 | entry type `node-addon` (Fire's card); `requirements.inference`; expressions `${inference.<endpoint>.url|key}` |
| H23, H25 | the tokens of decision 64; the AI nav area; `StatusChip` states `cold`, `bursting` |
| H24 | meters `AcceleratorSeconds`, `InferenceTokens`; the quotas of decision 52 |
| H30 | the host-privileged add-on rule; a firewall rule for port 7421; token audience `ever-inference` |
| H35 | installer flag `--inference`; Fire releases, the bundle catalog and chosen models in the air-gap bundle; `/rt/inference/*` hashed by path (its decision 27) |
| H36 | inference leaves its out-of-scope row; the API audit covers `inference` |
| H38 | scaler kind `inference`; `targets[].scaler` accepts `@<kind>` for a kind that reads the policy's own resource; `WakeRequest.reason` gains `Demand`; kind `inference-deployment` accepts the policy |
| H55 | the seam of decision 54 |
