# Spec H44: Bindings and app primitives — code gets typed handles to stores, queues and workflows, never a connection string

**Parents:** [H01](../022-resource-model/spec.md) (kinds, workload, releases, manifest v2),
[H09](../030-config-secrets/spec.md) (references to outputs, the resolver, leases), [H02](../023-durable-programs/spec.md)
(the engine under the workflow facade), [H14](../035-managed-databases/spec.md) (`database-engine`),
[H34](../055-object-storage-kms/spec.md) (`ObjectService`), [H30](../051-security-isolation/spec.md) (decision 18a
identity tokens; decisions 7, 8 networks), [H12](../033-preview-environments/spec.md) (decisions 5, 11, 15),
[H43](../064-functions/spec.md) (the function runtime consumes this model), H45 (enforces outbound access).

---

## 1. What this adds

H09 hands a workload other resources' outputs as variables: a connection string in the environment. H44 adds the second
form, a **binding**: the manifest names a capability ("this code may read and write store `sessions`"), the platform
resolves it per environment and per preview, and the code receives a typed handle. No address or secret is in the
code, so a preview can be rebound, local emulation is possible (H48), and code that was not granted a store cannot
reach it. H44 also adds the small data primitives bindings point at.

| Piece | Where |
|---|---|
| **The binding model**: `bindings[]` in resource specs and App manifest v2, binding kinds, resolution, grants | new plugin `bindings` (`p_bindings`); contract `crates/contracts/bindings` |
| **The binding gateway**: the node-local data plane every handle talks to | new T2 crate `crates/binding-gateway`; role `gateway` of the agent binary; a Deployment on clusters |
| **Key-value store**, **blob store** (with release-scoped stores), **queues**, **vector index** | plugins `kv`, `blobs`, `queues`, `vectors`, each with a contract crate of the same name |
| **Durable workflows for tenants' code** on H02 | plugin `workflows`, contract `crates/contracts/workflows` |
| **Usage analytics store**: write-only data points and a query API | plugin `datapoints`, contract `crates/contracts/datapoints` |
| **Feature flags** with an open-standard evaluation endpoint | plugin `appflags`, contract `crates/contracts/appflags` |
| **Email for apps**: sending domains and inbound routes | plugin `appmail`; the existing `crates/contracts/mail`, grown |
| **Outbound network access as a binding** | `bindings` declares; H43 and H45 enforce |
| Stateful single-writer actors | design direction only (decision 26) |

## 2. User scenarios

1. **A function with a store and a queue (P1).** Function `api` declares `CACHE` (kv `sessions`) and `JOBS`
   (queue `jobs`, produce) and calls `env.CACHE.put(…)`, `env.JOBS.send(…)`. *Test:* the release, the variables and the
   bundle hold no backing host or password (planted values; a `${{ db.url }}` variable is the control).
2. **A container uses the same store (P1).** Process `worker` declares `CACHE`; the SDK reads `EVER_ONE_BINDINGS_URL` and
   the identity token file. *Test:* node sandbox; a container without the binding gets `403 binding_denied`.
3. **A preview is rebound (P1).** Pull request 42 gets an empty `sessions`, a copy of vector index `docs` and a
   sandboxed mail domain. *Test:* preview writes are absent from the template's store (`shared` mode is the control).
4. **A release-scoped store rolls back (P1).** Release 7 ships 300 prerendered pages into store `pages`; release 8
   replaces them; a rollback to 7 serves 7's pages with no copy. *Test:* reads before and after `deployments.rollback`.
5. **A poisoned message (P1).** One message of ten throws: nine are acknowledged, the tenth is retried with back-off and
   reaches the dead-letter queue after five attempts; `queues.redrive` returns it. *Test:* fake clock.
6. **A workflow survives a crash (P1).** Step `charge`, a one-hour sleep, a wait for event `payment.received`, step
   `ship`; worker and node are killed between steps. *Test:* each step ran once; the instance ends `completed`.
7. **Mail in and out (P2).** `mail.acme.test` is verified; `env.MAIL.send(…)` delivers a signed message through the
   workspace's relay; mail to `support@` invokes the function's `email` handler. *Test:* capture transport, SMTP client.

## 3. Decisions

### 3.1 Ownership and where data lives

1. **Nine plugins, one model.** `bindings` owns declarations, resolution, grants and gateway state. Each primitive is a
   plugin that registers one resource kind (H01 `ResourceKinds`) and one binding kind (`BindingKinds`). No plugin
   depends on another; they meet in `crates/contracts/bindings` and through events.

   | Plugin id (schema) | Resource kind | Binding kind | Engines (real; fake) |
   |---|---|---|---|
   | `bindings` (`p_bindings`) | — | `network`, `service`, `database` | — |
   | `kv` (`p_kv`) | `kv` | `kv` | `postgres`; `fake` |
   | `blobs` (`p_blobs`) | `blob-store` | `blob` | `objects` (H34), `fs` (node directory); `fake` |
   | `queues` (`p_queues`) | `queue` | `queue` | `postgres`; `fake` |
   | `workflows` (`p_workflows`) | `workflow` | `workflow` | `programs` (H02); `fake` |
   | `vectors` (`p_vectors`) | `vector-index` | `vector` | `pgvector`; `fake` |
   | `datapoints` (`p_datapoints`) | `dataset` | `analytics` | `columnar` (ClickHouse, Apache-2.0), `postgres`; `fake` |
   | `appflags` (`p_appflags`) | `flag-set` | `flags` | `snapshot`; `fake` |
   | `appmail` (`p_appmail`) | `mail-domain` | `email` | the `mail` transports; capture |

   The ids `flags`, `analytics` and `mail` belong to One's own product flags, analytics and notification mail; they are
   not touched. No `token_prefixes` are needed: every permission token and action uses its plugin id.
2. **Tenant data never lives in One's database** (constitution III; architecture §13). The `p_*` schemas hold
   definitions, grants, limits, counters and addresses. Data lives in the environment's **backing**, on the capacity the
   environment runs on: (a) a PostgreSQL `database` resource (H14) for `kv`, `queue`, `vector-index` and workflow
   journals — `backing: auto` (default) creates the system resource `primitives` (engine `postgres`, flavour `vector`,
   smallest size, label `ever.system=primitives`) with the first such store; a store may name another PostgreSQL
   resource of its environment; the primitives use logical database and role `ever_primitives` (H14), on which the app's
   own roles hold no right; (b) an H34 bucket or a node directory for blobs (decision 19); (c) a ClickHouse `database`
   resource for datasets (decision 28). A system resource is an ordinary resource: H15 backups, H16 metrics, H14
   upgrades and `prevent_destroy` apply.
3. **The binding gateway is the data plane:** one Rust process (crate `crates/binding-gateway`, role `gateway` of the
   agent binary) per environment per node that hosts a bound workload, started by the agent as platform container
   `ever-gateway-<env8>` on the environment network; on clusters a Deployment per namespace. It serves the **data
   API**, verifies callers, enforces grants and limits, counts usage and reaches the backing through its engines. It
   never calls One on the request path: One pushes desired state with node command `bindings.apply` and does
   management reads and writes with `bindings.admin` (H04, additive). With the link down every data operation keeps
   working; only workflow scheduling (decision 24) and outbound mail (decision 30) wait. In the `preview` environment
   one gateway joins every trusted ref's network; an untrusted ref (H12 decision 9) gets its own gateway and its own
   logical database.

### 3.2 The binding model

4. **The `bindings` block** is additive to H01. In a resource spec: `bindings[]` on kinds `app`, `stack` (per process),
   `function` (per unit, H43), `job`, `service`, `zero-site`, `tenant-instance`. In App manifest v2:
   `processes[].bindings`, `functions[].bindings` (H43) and top-level `stores[]`, whose entries import as resources of
   a primitive kind. An entry is `{ name, kind, target?, access?, optional?, preview?, …options }`; `name` matches
   `^[A-Z][A-Z0-9_]{0,62}$`, unique per process or unit, at most 64 each. Documents without the block validate and
   hash as before.
5. **Binding kinds** (registered at boot; an unknown kind fails validation):

   | Kind | Target (resource kind) | Access modes (default first) | Options |
   |---|---|---|---|
   | `kv` | `kv` | `read-write`, `read` | `prefix` |
   | `blob` | `blob-store` | `read-write`, `read`, `write` | `prefix` |
   | `queue` | `queue` | `produce`, `consume`, `produce-consume` | — |
   | `workflow` | `workflow` | `start`, `manage` | — |
   | `vector` | `vector-index` | `read-write`, `query` | `namespace` |
   | `analytics` | `dataset` | `write`, `read` | — |
   | `flags` | `flag-set` | `evaluate` | — |
   | `email` | `mail-domain` | `send` | `from` (allowed senders) |
   | `database` | `database` (H14) | `connect` | `role` (default `app`) |
   | `service` | a routed resource (`app`, `function`, `stack` process, `zero-site`, `service`) | `call` | `process`, `port` |
   | `network` | none | — | `hosts[]` |

   Reserved for their owners: `assets` (H39), `sandbox` (H45), `inference` (H46), `private-service` (H47), `dispatch`
   (H51), `actor` (decision 26).
6. **Resolution happens at release time** (H01 decision 14) through the `BindingResolver` slot: a target is a resource
   **name** in the resource's own environment. `ResolvedBinding { name, kind, target_id, access, options }` is stored in
   the workload (`Process.bindings[]`, `FunctionUnit.bindings[]`: additive; canonical JSON omits them when empty). A
   missing target fails the release naming the binding unless `optional: true` (the handle is then absent). A target
   in another project is allowed only for kind `service`, under H09 decision 11's rule.
7. **Rebinding.** *Per environment:* the same name resolves to that environment's resource (H01 decision 8); a promote
   (H10) keeps the artefact and re-resolves bindings in the destination, as it does variables. *Per preview:* H12
   decision 5's order (same-ref sibling, then the preview base, never the template unless shared); each primitive
   kind's template store declares `preview.mode` (decision 15) and a binding may override it (`preview: { mode }`) or
   point elsewhere (`preview: { target }`). Untrusted previews (H12 decision 11) get only `fresh` stores and `sandbox`
   mail, whatever the manifest says.
8. **Bindings and H09 references are two views of one edge.** (a) H09 references keep working unchanged. (b) Every
   binding registers an edge (`KindRegistration.edges`, H25's canvas) and opens the same single network rule an H09
   reference opens (H30 decision 7). (c) `database` and `service` bindings compile, for containers and processes, to
   H09 reference variables (`<NAME>_URL` = `${{ <target>.<role>_url }}` or `${{ <target>.internal_url }}`; secrecy
   propagates per H09 decision 10): a declaration with no new secret path. (d) Each primitive kind declares outputs
   (`id`; `data_url` when exposed, decision 16) for code that wants plain variables. (e) A binding never carries a
   secret value: the grant lives in the gateway and the caller proves who it is.
9. **Outbound network access is a binding:** `{ name, kind: "network", hosts: ["api.example.com:443",
   "*.example.org:443"] }` (a port is required; `*` alone means "what the environment's egress policy allows").
   **H44 declares:** the block, its validation and the compiled `Process.egress { mode: policy | declared, hosts[] }`
   (additive workload field). No `network` binding = the environment policy (H30 decision 8, unchanged); one or more =
   `declared`: the union of the bindings, still inside the environment policy. **Enforcement:** for functions, H43's
   outbound guard; for containers and processes, H45's egress proxy (per-workload allow-list, logging, secret
   substitution; H45 may add an `inject[]` option, a key reserved here). Without H45, containers are enforced per
   environment: when every process of an environment is `declared`, `bindings` sets H30's `allowlist` to the union and
   the console says "enforced per environment".

### 3.3 Delivery

10. **To functions (H43): a native handle.** `env.<NAME>` is an object with the kind's interface. H43 loads one platform
    wrapper module per binding; it calls the gateway socket mounted into the runtime process with the process's
    per-generation key (H43 decision 19), which tenant code cannot read and which covers only that trust domain.
11. **To containers and processes: a node-local API.** Variables `EVER_ONE_BINDINGS_URL` (`unix:///run/ever/bindings.sock`;
    `http://<gateway>:7717` where the isolation level cannot pass a socket: `sandboxed`, `vm`, and on clusters the
    `ever-gateway` Service), `EVER_ONE_BINDINGS_TOKEN_FILE` and `EVER_ONE_BINDINGS` (names and kinds as JSON). The
    credential is H30 decision 18a's workload identity token: a process with bindings gets audience `ever-bindings`
    automatically (1 h, refreshed at half-life). The gateway verifies the ES256 signature offline against the keys in
    `bindings.apply` (both keys during a rotation), checks `aud`, `exp` and that the token's `(resource, release)` holds
    the binding named in the path: `401 invalid_token`, `403 binding_denied`. The socket is mounted read-only; H30's
    node firewall admits port 7717 from the environment's own networks only; on clusters a NetworkPolicy admits only
    pods One labelled, and the Deployment has two replicas when a bound workload has more than one.
12. **One data API, three clients.** The contract is the HTTP data API (`bindings-data.v1`: an OpenAPI document in
    `crates/contracts/bindings`; `/v1/<BINDING>/…`; JSON, raw bodies for values). Clients: H43's wrappers, the
    TypeScript SDK `@ever-one/bindings` (the same interfaces as `env`, for containers) and plain HTTP from any language
    (a Rust SDK is a later task). `ever-one bindings types --resource <r>` writes the TypeScript `Env` interface. A
    change in a handle's behaviour is gated by the resource's compatibility date; that rule is H42's.

### 3.4 Rules every primitive follows

13. **A primitive is a resource.** It registers through `KindRegistration` (schema, outputs, edges, `data_bearing`), has
    no process, and is brought up by its plugin's `provision` program (H02, group `resource-lifecycle`): ensure the
    backing, migrate the engine's schema (advisory lock; versions in `ever_meta.migrations`), push `bindings.apply`,
    report `running`. Create, update and delete are H01's `resources.*`; delete follows H01 decisions 11 and 30.
14. **Limits are published and adjustable.** Defaults and maxima are installation settings (`<plugin>.limits`); plan
    ceilings come through H24's `Quotas` slot (kind `setting`); a store's spec may lower a value. The gateway enforces
    them with `413` or `429` and a problem document naming the limit key; `GET /v1/bindings/limits` returns the
    effective table. Defaults (operator maximum in brackets):

    | Kind | Limits |
    |---|---|
    | `kv` | key ≤ 512 bytes; value ≤ 1 MiB (25 MiB); metadata ≤ 1,024 bytes; TTL ≥ 60 s; list page ≤ 1,000; `getMany` ≤ 100 keys; 1,000 operations/s per store |
    | `blob-store` | key ≤ 1,024 bytes; object ≤ 5 GiB (`objects`) or 1 GiB (`fs`); metadata ≤ 2 KiB; list page ≤ 1,000 |
    | `queue` | message ≤ 256 KiB; batch ≤ 100 messages and 1 MiB; delay ≤ 7 days; visibility timeout 30 s (≤ 12 h); retention 4 days (≤ 14); `max_attempts` 5 (≤ 100); backlog ≤ 10 GiB; 1,000 messages/s; push concurrency 1 (≤ 20) |
    | `workflow` | steps per instance 10,000 (25,000); step result ≤ 1 MiB; journal per instance ≤ 100 MiB (1 GiB); parameters and event payload ≤ 1 MiB; sleep ≤ 365 days; running instances per workflow 100 (10,000), more wait in order; 100 creations/s; retention after the end 7 days (≤ 90) |
    | `vector-index` | dimensions ≤ 2,000; metadata ≤ 10 KiB; `topK` ≤ 100; upsert batch ≤ 1,000; indexed metadata fields ≤ 10; 5,000,000 vectors |
    | `dataset` | a point: one `index` ≤ 96 bytes, ≤ 20 labels of ≤ 1 KiB, ≤ 20 numeric values; 250 points per invocation or request; retention 90 days (≤ 730); a query ≤ 30 s, ≤ 10 GiB read, ≤ 10,000 rows |
    | `flag-set` | 1,000 flags; 50 rules per flag; a flag ≤ 64 KiB; evaluation context ≤ 16 KiB |
    | `mail-domain` | message ≤ 10 MiB out, ≤ 25 MiB in; ≤ 50 recipients; 100 messages/h in a domain's first 24 h, then 1,000/h |
15. **What a preview gets, what is backed up, what is counted:**

    | Kind | Preview default (other modes) | Backup hook (H15 `BackupSources`) | Export before destroy | Counters |
    |---|---|---|---|---|
    | `kv` | `fresh` (`copy` ≤ 1 GiB, `shared` read-only) | backing database backup; per-store dump | NDJSON | reads, writes, lists, bytes |
    | `blob-store` | `fresh` (`copy` ≤ 10 GiB, `shared` read-only); `scope: release` is per release | bucket copy or directory archive | tar | reads, writes, bytes |
    | `queue` | `fresh` (`shared-produce`); a preview never consumes a shared queue | off (`backup: true` dumps visible messages) | NDJSON | messages in, deliveries, dead |
    | `workflow` | `fresh` | backing database backup | NDJSON journal | instances, steps |
    | `vector-index` | `copy` from a non-production template ≤ 100,000 vectors, else `fresh` (`shared` read-only) | backing database backup | NDJSON | upserts, queries, vectors |
    | `dataset` | `fresh` (`discard`) | the columnar instance's backup (H14) | NDJSON | points, queries |
    | `flag-set` | `copy` (`shared`) | One's own backup (definitions are configuration) | JSON; manifest export | evaluations |
    | `mail-domain` | `sandbox`: sends are captured, nothing is delivered, inbound off (`shared`) | — | — | sent, received, failed |

    `copy` and `shared` from `production` or a protected environment need H12 decision 16's flag; `fork` is `copy`
    done by copy-on-write where the engine can (H29).
16. **A public data endpoint is opt-in.** `expose: { public: true }` on `kv`, `blob-store`, `queue`, `vector-index`,
    `dataset` or `flag-set` adds an H06 route `https://<store>-<env>-<project>.<zone>/v1/…` to the gateway's public
    listener. Callers send a **store token** (`onb_<prefix>_<secret>`: shown once, stored as a hash, scoped to access
    modes and an optional prefix, optional expiry, 100 requests/s). It is the "pull over HTTP" path of queues and the
    endpoint client-side flag SDKs use. Without `expose` a store has no address outside its environment.
17. **Meters (handed to H24).** No primitive adds a priced meter. Storage is already time: the backing database is
    `WorkloadMinutes` + `VolumeGibHours` (H24 decision 4), blobs on Ever-managed storage are `ObjectGibHours`, BYO adds
    nothing. Compute is the caller's (H43's meters for functions). The gateway counts operations per store per minute;
    `bindings` rolls them hourly into one zero-rated meter `PrimitiveOperations` (`primitive_operations`, `detail =
    <kind>.<counter>`, attributed to project, environment and resource) for the usage page, quotas and H51. Quota
    keys: `stores.count` (10 / 200 / 2,000 by plan), `stores.operations_per_day` (Ever-managed capacity),
    `workflows.instances` (running: 100 / 10,000 / 100,000), `appmail.messages_per_day`.

### 3.5 Key-value store

18. **Kind `kv`: one namespace of keys** (a binding may narrow to a `prefix`). Operations: `get(key, { type, cacheTtl })`,
    `getWithMetadata`, `getMany(keys)`, `put(key, value, { expirationTtl | expiration, metadata, ifVersion })`,
    `delete(key)`, `list({ prefix, limit, cursor })`; every entry has a `version` counter for compare-and-set.
    **Where:** table `ever_kv.entries` in the backing database; expired rows are invisible at once and swept every
    minute. **Consistency:** a write is durable and linearizable when `put` returns; a read goes to the backing primary
    and sees every earlier write, **unless** the caller opts into the node-local read cache (`cacheTtl` on a read, or
    `read_cache: { ttl_seconds }` on the store; off by default). A cached read is stale by at most its TTL (minimum
    5 s, default 60 s); the gateway drops its own entry on every write through it and other gateways drop theirs
    within about a second (`LISTEN/NOTIFY`), so the TTL is the bound, not the usual case. Misses are cached too. The
    cache is in memory, at most 64 MiB per environment per node.

### 3.6 Blob store

19. **Kind `blob-store`: a per-app namespace of objects.** Engine `objects`: one bucket per environment from H34's
    `ObjectService` (or a bucket the workspace connected through H34's external engine), each store under
    `s/<store id>/`; the engine must report `conditional_writes`. Engine `fs`: a directory on named volume
    `ever-blobs-<env8>` (H13), for small installs, allowed while the bound workloads sit on one node. `engine: auto`
    picks `objects` where the target has an object service, else `fs`. Operations: `get(key, { range, ifNoneMatch })`,
    `head`, `put(key, body, { contentType, metadata, onlyIfNew, onlyIfMatch })`, `delete(key, { onlyIfMatch })`,
    `list({ prefix, delimiter, limit, cursor })`, `copy`. Every object has a strong **ETag** (`objects`: the engine's;
    `fs`: SHA-256 of the content). `onlyIfNew` and `onlyIfMatch` are atomic: one of two racing writers wins, the other
    gets `412 precondition_failed`. **Consistency:** read-after-write per object and per list.
20. **Release-scoped stores.** `scope: release` gives a store one **generation per release**: keys live under
    `r/<release id>/` and a binding in release R resolves to generation R. A generation is created with the release
    (H01 `Releases::create`) and filled before the release can serve: files in the build output's blob directory (H42
    names it) are uploaded by the build's artefact step (H11) under the build's own grant, so a failed build or deploy
    never touches the serving generation. Code may write to its generation at run time. **Rollback needs no copy:** the
    environment points at release R−1 again and its generation is still there. A generation is deleted when its release
    leaves H01's keep set (`Releases::keep_set`). H39's incremental-regeneration contract and prerendered pages use
    this store; H39 owns that contract.

### 3.7 Queues

21. **Kind `queue`: at-least-once delivery.** A message is delivered until a consumer acknowledges it or its attempts
    run out; order is best effort. Producer: `send(body, { delaySeconds, contentType, dedupeKey })`, `sendBatch`
    (`dedupeKey` drops a second send with the same key within 5 minutes). Engine `postgres`: table
    `ever_queue.messages`, claimed with `FOR UPDATE SKIP LOCKED`; a claim sets `visible_at = now + visibility timeout`
    and a `lease_id`; an unacknowledged message reappears when the timeout passes. Retry delay is `base × 2^(attempts−1)`
    (base 10 s, cap 1 h) unless the consumer names one. After `max_attempts` a message moves to the queue named in
    `dead_letter`; with none it stays in the queue's own dead list until retention ends, listable and re-drivable
    (`queues.redrive`). Nothing is dropped silently.
22. **Consumers:** one push consumer **or** pull consumers per queue. *Push to a function:* `{ function, batch_size (10),
    max_wait_ms (5,000; ≤ 60,000), concurrency }`: the gateway's dispatcher claims a batch and invokes the function's
    `queue` handler through H43's invocation protocol; the handler acknowledges or retries each message, and a thrown
    error retries every message it did not acknowledge. *Push to HTTP:* `{ http: { resource, path } | { url } }` posts
    the batch as JSON; `2xx` acknowledges all, a body `{ "retry": [ids] }` retries some, anything else retries all.
    *Pull over HTTP:* `POST …/queue:pull { batch_size, visibility_timeout_ms }` returns messages with lease ids and
    `POST …/queue:ack { acks[], retries[] }` settles them, through a `consume` binding or the public endpoint
    (decision 16). Dispatchers on several nodes may serve one queue; row locks keep each lease single.

### 3.8 Durable workflows for tenants' code

23. **Kind `workflow`: a tenant-scoped facade over H02.** Spec: `{ handler: { function, export } | { http: { resource,
    path } }, retention_days, max_running, step_defaults }`. One H02 definition, `workflows.instance`, runs every
    instance; its row holds only control data (workflow id, release, step cursor, counters, wake time). The **journal**
    (step names, results, events, errors) lives in the backing database (`ever_wf.*`) and never enters One's database.
    Definitions are namespaced by resource; an instance id is `wfi_<ULID>` plus an optional caller id unique per
    workflow (a second create with the same id returns the first instance). H02 gives leases, retries, deadlines,
    wake-ups and cancellation. H44 adds two properties to H02 definitions: `lane` (tenant instances run in their own
    worker lane with a bounded share, so they cannot starve platform programs) and `listed: false` (they stay out of the
    console's Operations page).
24. **Turns and replay.** The program asks the node for a **turn**: the handler is invoked with the instance; the SDK
    re-runs the workflow function from the top, returns recorded results for finished steps and executes the next ones,
    committing each result to the journal through the gateway before it continues. A turn ends when the function
    completes, fails, sleeps, waits for an event or uses up its invocation budget; its outcome (state, wake time,
    counters; no payload) returns to the program, which waits and starts the next turn. A crash replays from the
    journal: finished steps never run again; the step in flight runs again, so steps are at-least-once and should be
    idempotent, and code outside steps must be deterministic. While One or the link is down no new turn starts and
    nothing is lost.
25. **SDK and quotas.** TypeScript first, in `@ever-one/bindings/workflows`: `defineWorkflow(name, async (step, event) =>
    …)`; `step.do(name, [{ retries: { limit, delay, backoff }, timeout }], fn)`, `step.sleep(name, duration)`,
    `step.sleepUntil(name, date)`, `step.waitForEvent(name, { type, timeout })`. The handle: `create({ id?, params })`,
    `get(id)` → `status()`, `sendEvent({ type, payload })`, `pause()`, `resume()`, `terminate()`, `restart()`. Statuses:
    `queued`, `running`, `sleeping`, `waiting`, `paused`, `completed`, `failed`, `terminated`. An event sent before its
    wait is kept until consumed. Quotas are decision 14's `workflow` row, enforced by `workflows` (admission, running
    count, creation rate) and the gateway (step count, result and journal size): a breach fails the step or the create
    with `workflow_step_limit`, `workflow_state_limit` or `workflow_rate_limit`, never silently. Ended instances and
    their journals are deleted after `retention_days`.

### 3.9 Stateful single-writer actors (later phase)

26. **Direction, not built here.** An actor is one instance of a class per id: single-threaded, with private
    transactional storage next to its compute, and timers and connections that survive its eviction. One will take it
    from the function runtime's own cluster mode (each actor's ownership is a record claimed by conditional write in a
    bucket; its storage is an embedded database whose page log is shipped to peers and the bucket) and will not build a
    second implementation. **Preconditions**, checked before a later spec builds actors: (P1) that cluster mode has left
    experimental status upstream and passes H43's capability probe; (P2) H34's engines pass a conditional-write
    self-test — conditional create, conditional overwrite (`If-Match`), read-after-write, ranged reads; the gateway runs
    the same four-write test before it uses a bucket — which needs an addition to H34 for conditional overwrite; (P3)
    H26 pools give actor processes a private node-to-node path; (P4) H43's trust-domain rule holds for them. With
    actors, `kv` and `queue` may gain an actor-backed engine behind their unchanged contracts.

### 3.10 Vector index, usage analytics, feature flags

27. **Kind `vector-index`** on the backing PostgreSQL with its vector extension (H14 flavour `vector`). Spec
    `{ dimensions, metric: cosine | euclidean | dot, metadata_indexes[] }`, fixed at creation. Operations:
    `upsert(vectors[])`, `query(vector, { topK, filter, namespace, returnValues, returnMetadata })`, `getByIds`,
    `deleteByIds`, `describe`; filters on declared metadata fields (`eq`, `ne`, `in`, `lt`, `gt`). **Consistency:** a
    query sees every committed upsert; results are approximate nearest neighbours (an HNSW index).
28. **Kind `dataset`: write-only data points.** `write({ index, labels, values, at? })` never blocks or fails the caller;
    the gateway batches points (1 s or 1,000) into engine `columnar` (a ClickHouse `database` resource; system resource
    `analytics` under `backing: auto`) or, where no columnar engine may run, engine `postgres` (a partitioned table in
    the backing database). **Consistency:** eventual; points are queryable within 10 s; a gateway crash may lose its
    unflushed second. **Query API:** a structured query (aggregations `sum`, `count`, `avg`, `min`, `max`, `quantile`;
    filters on `index`, labels and time; group by labels and a time bucket) that both engines answer the same way,
    through `datapoints.query`, REST and a `read` binding; engines reporting `sql` also accept one read-only `SELECT`
    over the dataset's table.
29. **Kind `flag-set`: flags evaluated next to the code.** A flag has a type (boolean, string, number, object), variants,
    a default variant and ordered rules: conditions on context attributes, then a variant or a weighted rollout
    bucketed by SHA-256 of flag key and `targetingKey` (a context keeps its bucket and only moves forward as a weight
    grows). Definitions are configuration in `p_appflags`, per environment, audited. `bindings.apply` carries the set
    as a versioned snapshot and the gateway evaluates in memory. It serves the **OpenFeature Remote Evaluation
    Protocol** (single and bulk evaluation with `ETag`; an open standard, Apache-2.0), so any OpenFeature SDK with a
    remote-evaluation provider works unchanged; the handle offers `getBooleanValue`, `getStringValue`,
    `getNumberValue`, `getObjectValue` and their `…Details` forms. **Consistency:** a change reaches every linked
    gateway within 5 s; an unlinked gateway serves its last snapshot.

### 3.11 Email for apps

30. **Kind `mail-domain`; outbound through the `mail` contract.** Spec `{ domain, sending: { transport, dkim_selector,
    from[] }, receiving: { routes[] } }`. The DKIM key pair is an H09 generated `keypair` variable at resource scope.
    Program `appmail.verify` checks the DKIM record (required to send) and the MX record (required to receive),
    reports SPF and DMARC as advice, and writes the records itself where an H06 DNS provider is connected; an
    unverified domain sends and receives nothing. `env.MAIL.send({ from, to, cc, bcc, replyTo, subject, text, html,
    headers, attachments })` is accepted by the gateway into a local outbox queue and answers `{ id }`; the agent
    carries it up the link; `appmail` signs it with the domain's key and hands it to a `MailTransport`. `transport` is
    a **workspace mail connection** (relay credentials as H09 secrets; `MailTransport::send_as`, an additive method
    whose default refuses) or `installation` (the operator's transport, only when setting
    `appmail.installation_transport` is on: default on for self-hosted installs, off on the hosted one). The body
    passes through One in memory and is never stored; `p_appmail.messages` keeps id, domain, recipient count, size and
    status (`queued`, `sent`, `failed`).
31. **Inbound terminates on the node:** the gateway's SMTP listener behind an H06 TCP route on port 25 (STARTTLS with
    the route's certificate). It accepts mail only for verified domains with a matching route (`550` otherwise),
    records SPF, DKIM and DMARC results, stores the raw message in the environment's system blob store `_mail`
    (retention 7 days) and delivers `{ id, from, to, size, auth, blob key }` to the route's target — a function's
    `email` handler (H43), a queue or an HTTP endpoint — under the queue retry rules. No content reaches One.

### 3.12 Surfaces (constitution IX)

32. **Stores are resources**, so create, update, move, clone, delete, import and export are H01's `resources.*` on every
    surface. Each plugin adds actions, each on REST under `/v1/<plugin id>/…`, the CLI and MCP:
    `bindings.list|get|check|types|limits`, `bindings.tokens.create|list|revoke`; `kv.keys.list|get|put|delete`,
    `kv.purge`; `blobs.objects.list|head|get|put|delete`, `blobs.generations.list`;
    `queues.stats|peek|send|purge|redrive|pause|resume`; `workflows.instances.list|get|create|event|pause|resume|
    terminate|restart`, `workflows.steps.list`; `vectors.describe|query|delete`; `datapoints.query|describe`;
    `appflags.list|get|set|delete|evaluate|history`; `appmail.verify|send_test|messages.list|captured.list`.
    Management access to data travels `bindings.admin` (page ≤ 100, value preview ≤ 64 KiB); writes are audited by
    name, never by value. CLI: `ever-one bindings|kv|blobs|queues|workflows|vectors|datapoints|flags|mail …`.
33. **Permissions:** `<plugin id>:read`, `:write` (definitions and data), `:manage` (purge, redrive, tokens, terminate);
    browsing a `production` store's data needs `:manage`. **Topics** (allow-listed fields; never a key, a value or an
    address): `bindings:<workspace>` (`binding.changed`, `store.limit_reached`, `store.backing_unavailable`),
    `queues:<workspace>` (`queue.stats`, coalesced to one per queue per 5 s; `queue.dead_letter`),
    `workflows:<workspace>` (`workflow.instance`: `id, workflow_id, status, steps`), `appmail:<workspace>`
    (`mail.status`). **H17 events:** `queue.dead_letter`, `queue.backlog_high`, `workflow.failed`,
    `store.limit_reached`, `store.backing_unavailable`, `appmail.domain_unverified`, `appmail.send_failed`.
    **Console:** a Bindings tab on every resource that can hold them (name, kind, target, access, what a preview gets);
    a Stores page per project; one page per kind (key browser, object browser, queue depth with dead list and redrive,
    workflow instances with a step timeline, index description and query box, dataset query, flag editor with rollout
    slider and history, mail domain with DNS records and captured messages).

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/bindings` | T1 | new: `BindingKind`, `BindingKinds`, `ResolvedBinding`, `BindingResolver`, `GatewayState`, grants, store tokens, the data API document; slots `Kv`, `Blobs`, `Queues` for other plugins (H43, H39) |
| `crates/contracts/{kv,blobs,queues,workflows,vectors,datapoints,appflags}` | T1 | new: one engine trait and one conformance suite each |
| `crates/contracts/mail` | T1 | `MailTransport::send_as` (default refuses), `SenderIdentity` |
| `crates/contracts/deploy` | T1 | workload fields `Process.bindings[]`, `Process.egress`; capability key `bindings` |
| `crates/contracts/node-proto` | T1 | commands `bindings.apply`, `bindings.admin`; events `bindings.usage`, `workflow.turn_done`, `appmail.outbound` |
| `crates/contracts/billing` | T1 | meter `PrimitiveOperations` |
| `crates/binding-gateway` | T2 | new: socket and TCP servers, token check, grants, limits, engines (`postgres`, `objects`, `fs`, `pgvector`, `columnar`, `snapshot`, fakes), queue dispatcher, SMTP listener, counters |
| `crates/programs` | T2 | definition properties `lane` and `listed` (an addition to H02) |
| `crates/plugins/{bindings,kv,blobs,queues,workflows,vectors,datapoints,appflags,appmail}` | T4 | new: schemas, kind and binding-kind registrations, programs, actions, routes, topics |
| `crates/plugins/resources`, `apps`, `previews` | T4 | manifest v2 `stores[]` and `bindings`; the resolver call in `Releases::create`; the preview hook of decision 15 |
| `crates/runner-agent`, `crates/k8s-render` | T2 | the gateway container, socket mount, command and event forwarding; the gateway Deployment, Service, NetworkPolicy |
| `packages/sdk/one-bindings`, `packages/plugins/<each id>` | — | `@ever-one/bindings` (handles, workflow SDK, types); the console pages of decision 33 |

## 5. Surfaces

See decisions 32 and 33. Every page shows the equivalent CLI command; a data browser reading through an offline node
says "as of {time}" (constitution IV).

## 6. Acceptance criteria

- **A-H44-1** Documents without `bindings` and `stores` validate, import, export and hash as before (golden hashes; the
  v1 render fixture is byte-identical).
- **A-H44-2** A binding resolves in its own environment; a missing target fails the release naming it (`optional` is the
  control); a cross-project target is refused for every kind but `service`.
- **A-H44-3** With bindings only, no release row, variable, event, audit row, log line or bundle contains a backing
  address or credential (planted values; an H09 reference is the control).
- **A-H44-4** The gateway refuses a missing, expired, wrong-audience or wrong-resource token and a binding the caller's
  release does not hold; it serves with the link down; a rotated signing key is accepted during the overlap.
- **A-H44-5** One suite of handle calls passes over three transports: function wrapper, node socket, cluster Service.
- **A-H44-6** Each primitive's conformance suite passes on its fake and on every real engine (PostgreSQL in the node
  sandbox; H34's fake and `fs`; both dataset engines).
- **A-H44-7** `kv`: compare-and-set admits one of two racing writers; an expired key is never returned; a cached read is
  never older than its TTL (fake clock) and a write through the same gateway is visible at once; uncached reads always
  see the last write.
- **A-H44-8** `blob-store`: `onlyIfNew` and `onlyIfMatch` are atomic under 100 racing writers on both engines.
- **A-H44-9** Release-scoped store: a build upload is invisible to the serving release; after a rollback the binding
  reads the old release's objects; a failed deploy changes nothing; pruning a release deletes its generation only.
- **A-H44-10** `queue`: every message is delivered at least once under consumer crashes (property test over crash
  points); delays and visibility timeouts hold on the fake clock; a failing message reaches the dead-letter queue, or
  the dead list, after `max_attempts` and can be re-driven; two dispatchers never deliver one lease twice; pull works
  through a `consume` binding and through the public endpoint, and a token without `consume` gets 403.
- **A-H44-11** Workflow: killing the worker or the node at every step boundary and inside a step ends `completed` with
  each finished step executed once; sleep and event wait resume on the fake clock; an early event is delivered.
- **A-H44-12** Workflow quotas: step 10,001, an oversize result, an oversize journal and instance 101 fail or wait as
  decision 25 says; tenant instances are absent from the Operations page; a full tenant lane does not delay a platform
  program (control: lanes off).
- **A-H44-13** No step result, event payload, key, value, message or mail body is ever written to One's database or
  outbox (planted values across every `p_*` schema; a deliberately mis-routed write is the control).
- **A-H44-14** Vector queries return the exact neighbours on a 1,000-vector fixture and respect filters and namespaces;
  a wrong dimension is refused.
- **A-H44-15** Dataset: 10,000 points are queryable within 10 s; structured queries agree on both engines; a write
  statement, a second statement and an over-limit query are refused.
- **A-H44-16** Flags: evaluations match a fixture table for every operator; rollout buckets are stable and only move
  forward; a change reaches a linked gateway within 5 s; the remote-evaluation endpoints pass the protocol's cases.
- **A-H44-17** Mail: an unverified domain sends nothing; a verified one produces a DKIM signature that verifies;
  inbound for an unknown recipient answers 550; a preview's send is captured, not delivered.
- **A-H44-18** Previews: each kind gets decision 15's default; `copy` respects its cap; an untrusted preview gets only
  `fresh` and `sandbox`; a preview never consumes a shared queue.
- **A-H44-19** `network`: a `declared` function reaches only its hosts (the declared host is the control); for
  containers the per-environment fallback admits exactly the union.
- **A-H44-20** Every row of decision 14's table is enforced with the documented status and limit key; an operator
  change applies without restarting workloads.
- **A-H44-21** Each data-bearing kind exports before destroy and is listed in `BackupSources`; restoring the backing
  database's backup brings its stores back.
- **A-H44-22** Counters reach H24 as hourly `PrimitiveOperations` events, idempotent on replay; nothing is priced.
- **A-H44-23** Every action is reachable from REST, CLI and MCP; browsing a production store without `:manage` is
  refused.

## 8. Not in this spec

The function runtime and how it loads wrappers (H43); the egress proxy, its logging and secret substitution (H45);
local simulators and remote bindings (H48); a private service on another site as a binding (H47); the cache and
incremental-regeneration contract that uses these stores (H39); tenants' code dispatch and per-tenant metering views
(H51); stores replicated across regions (H56); a relational database per app (H14); an ordered log or stream
primitive; bounce and complaint processing and spam filtering for mail; actors (decision 26).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H44-1 | Where primitive data lives | In the environment's backing on its own capacity, never in One's database. |
| Q-H44-2 | Backing instances per environment | One system PostgreSQL per environment; a store may name another. |
| Q-H44-3 | The key-value read cache by default | Off: reads are strongly consistent; the cache is opt-in with a stated bound. |
| Q-H44-4 | Scope of a gateway | Per environment per node: it holds one environment's credentials only. |
| Q-H44-5 | Priced operations (reads, messages, steps) | None: counted and quota-limited, zero-rated; storage and compute are time meters. |
| Q-H44-6 | Default preview mode per kind | As decision 15 says: no shared data by default; copies only from non-production. |
| Q-H44-7 | The columnar engine on small installs | Optional: `dataset` falls back to engine `postgres`. |
| Q-H44-8 | Tenants' mail on the installation's transport | Allowed when self-hosted. On the hosted installation a workspace connects its own relay. |
| Q-H44-9 | Names `appflags`, `appmail`, `datapoints` | These names, because `flags`, `mail` and `analytics` are One's own plugins. |
| Q-H44-10 | Queue ordering | Best effort; no strict-order option without actors. |
| Q-H44-11 | Owner of the app-side TypeScript SDK | H44 (`@ever-one/bindings`); H36's `@ever-one/sdk` stays the management client. |
| Q-H44-12 | Conditional overwrite in H34 | Part of H34 through §11; `objects` is refused on engines without it. |

## 10. Constitution check

I (nine plugins; every engine behind a contract with a fake; no sibling edge) ✓ · II (ClickHouse and the vector
extension are operated under H14's licence policy; mail crates and the flag protocol are MIT or Apache-2.0, gated by
`cargo deny`) ✓ · III (tenant data stays on tenant capacity; every store exports; no priced operation) ✓ · IV (topics
with allow-listed fields; browsers work with the stream down) ✓ · V (budget: p99 ≤ 5 ms for an uncached `kv` read in
the node sandbox) ✓ · VI ✓ · VII (conformance per engine; planted-value scans with controls) ✓ · VIII (nothing new is
required: the backing is created on first use) ✓ · IX ✓ · X ✓ · XI ✓ · XII ✓ · XIII (D-H0) ✓.
