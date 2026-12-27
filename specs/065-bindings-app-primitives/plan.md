# Plan H44: bindings and app primitives

Spec: [spec.md](spec.md). Constitution check: spec §10. Two databases appear below: **One's** (control data only) and
the environment's **backing** (tenant data, spec decision 2).

## 1. Data model

```sql
-- One's database: p_bindings
CREATE TABLE p_bindings.grants (              -- one row per resolved binding of a live release
  workspace_id TEXT NOT NULL, environment_id TEXT NOT NULL, resource_id TEXT NOT NULL, release_id TEXT NOT NULL,
  unit TEXT NOT NULL DEFAULT '',              -- process or function unit
  name TEXT NOT NULL, kind TEXT NOT NULL, target_id TEXT, access TEXT, options JSONB NOT NULL DEFAULT '{}',
  PRIMARY KEY (release_id, unit, name)
);
CREATE INDEX grants_env ON p_bindings.grants (environment_id);
CREATE INDEX grants_target ON p_bindings.grants (target_id);
CREATE TABLE p_bindings.store_tokens (        -- public data endpoint tokens (decision 16)
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, store_id TEXT NOT NULL, prefix TEXT NOT NULL UNIQUE,
  secret_sha256 BYTEA NOT NULL, access TEXT[] NOT NULL, key_prefix TEXT, expires_at TIMESTAMPTZ,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), revoked_at TIMESTAMPTZ
);
CREATE TABLE p_bindings.gateways (            -- desired and observed gateway state per (target, environment, ref)
  target_id TEXT NOT NULL, node_id TEXT NOT NULL DEFAULT '', environment_id TEXT NOT NULL, ref_key TEXT NOT NULL DEFAULT '',
  desired_version BIGINT NOT NULL, applied_version BIGINT, state_hash TEXT, status TEXT NOT NULL, seen_at TIMESTAMPTZ,
  PRIMARY KEY (target_id, node_id, environment_id, ref_key)
);
CREATE TABLE p_bindings.usage_hours (         -- counters before the roll-up to H24
  store_id TEXT NOT NULL, hour TIMESTAMPTZ NOT NULL, counter TEXT NOT NULL, quantity BIGINT NOT NULL,
  PRIMARY KEY (store_id, hour, counter)
);
-- Every primitive plugin: p_<id>.stores (resource_id PK, workspace_id, environment_id, engine, backing_resource_id,
--   schema_version, status, size_bytes, items, limits JSONB, observed_at). Plus:
-- p_queues.consumers (queue_id, kind push_function|push_http|pull, target JSONB, batch_size, max_wait_ms, concurrency, paused)
-- p_blobs.generations (store_id, release_id, status filling|ready|deleting, objects, bytes, created_at)  PK (store_id, release_id)
-- p_workflows.instances (id wfi_…, workflow_id, external_id, release_id, program_id, status, steps, journal_bytes,
--   error_code, created_at, ended_at, expires_at)  UNIQUE (workflow_id, external_id)   -- no payload columns
-- p_appflags.flags (set_id, key, definition JSONB, version, updated_by, updated_at)  PK (set_id, key); p_appflags.history
-- p_appmail.domains (resource_id PK, domain UNIQUE, dkim_selector, dkim_var_id, verified JSONB, checked_at);
-- p_appmail.connections (id mcn_…, workspace_id, transport, config JSONB, credential_var_id);
-- p_appmail.messages (id eml_…, domain_id, direction, recipients INT, bytes BIGINT, status, error_code, at);
-- p_appmail.captured (preview sends: id, domain_id, ref_key, headers JSONB, blob_key, at)   -- body stays in the blob store
```

```sql
-- The backing database (ever_primitives), migrated by the gateway's engines
CREATE TABLE ever_kv.entries (
  store_id TEXT NOT NULL, key TEXT NOT NULL COLLATE "C", value BYTEA NOT NULL, metadata JSONB,
  version BIGINT NOT NULL DEFAULT 1, expires_at TIMESTAMPTZ, updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (store_id, key)
);
CREATE INDEX entries_expiry ON ever_kv.entries (expires_at) WHERE expires_at IS NOT NULL;
CREATE TABLE ever_queue.messages (
  queue_id TEXT NOT NULL, id BIGINT GENERATED ALWAYS AS IDENTITY, body BYTEA NOT NULL, content_type TEXT,
  dedupe_key TEXT, attempts INT NOT NULL DEFAULT 0, state TEXT NOT NULL DEFAULT 'ready',   -- ready|dead
  visible_at TIMESTAMPTZ NOT NULL DEFAULT now(), lease_id UUID, enqueued_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  expires_at TIMESTAMPTZ NOT NULL, last_error TEXT, PRIMARY KEY (queue_id, id)
);
CREATE INDEX messages_ready ON ever_queue.messages (queue_id, visible_at) WHERE state = 'ready';
CREATE UNIQUE INDEX messages_dedupe ON ever_queue.messages (queue_id, dedupe_key) WHERE dedupe_key IS NOT NULL;
-- ever_vector.v_<store ulid> (id TEXT, namespace TEXT DEFAULT '', embedding vector(<dimensions>), metadata JSONB,
--   PRIMARY KEY (namespace, id)); HNSW index with the store's metric (m 16, ef_construction 64); btree on declared fields.
-- ever_wf.steps (instance_id, seq INT, name, kind do|sleep|wait, status, result BYTEA, error JSONB, attempts,
--   started_at, ended_at, PRIMARY KEY (instance_id, seq));  ever_wf.events (instance_id, id, type, payload BYTEA,
--   consumed_seq INT, at);  ever_wf.params (instance_id PK, params BYTEA, output BYTEA).
-- ever_data.p_<store ulid> (engine `postgres` of dataset): (at, index, labels JSONB, vals JSONB), daily partitions.
```

Blobs: `objects` keys `s/<store id>/k/<key>` and `s/<store id>/r/<release id>/<key>`; `fs` paths
`<volume>/<store id>/{k|r/<release id>}/<sha256(key)[0..2]>/<urlencoded key>` with a sidecar `.meta` (content type,
metadata, ETag) written by atomic rename under a per-key lock file. Columnar dataset table: `ever_datapoints.d_<ulid>
(at DateTime64(3), index String, labels Map(String, String), vals Map(String, Float64))`, `MergeTree ORDER BY (index, at)
PARTITION BY toDate(at) TTL at + <retention>`; queries run as a read-only role with `max_execution_time`,
`max_bytes_to_read`, `max_result_rows` set from spec decision 14.

## 2. Contracts

- **`crates/contracts/bindings`** (T1): `BindingKind { id, target_kinds, access_modes, options_schema, compile:
  fn(&Binding, &ResolveCx) -> Result<ResolvedBinding>, env_variables: fn(&ResolvedBinding) -> Vec<EnvVar>, preview:
  PreviewHook }`; registry `BindingKinds`; slot `BindingResolver::resolve(&mut PgConnection, resource, environment,
  ref_key, &[Binding]) -> Vec<ResolvedBinding>` (filled by `bindings`, called from `Releases::create` and by H09's
  resolver for decision 8c's variables); `GatewayState { version, issuer_keys, grants[], stores[] (id, kind, engine,
  backing ref, limits), tokens[], runtime_keys[], flag_snapshots[], consumers[], mail_routes[] }` with a stable hash; `PreviewHook {
  default_mode, modes, instantiate(template, ref_key, mode) }`; `StoreAdmin` request and response types for
  `bindings.admin`; control-plane slots other plugins call (each sends `bindings.admin` to a node that hosts the
  store's gateway): `Kv::{get, put, delete}`, `Blobs::{put_stream, get_stream, delete, create_generation,
  delete_generation}`, `Queues::{send, send_batch, ensure_system_queue,
  set_trigger_consumer}` (the last two serve H43's system queues and queue triggers).
- **Engine traits** (T1, one crate each, async, object-safe; every method takes the store id):
  `KvEngine { get, get_many, put (cas), delete, list, sweep_expired, size }` ·
  `BlobEngine { head, get (range), put (PutCondition), delete (if_match), list, copy, delete_prefix, self_test }` ·
  `QueueEngine { send, claim (batch, visibility), ack, retry, extend, dead_list, redrive, purge, stats, expire }` ·
  `VectorEngine { create_index, upsert, query, get, delete, describe }` ·
  `DatapointEngine { ensure, write_batch, query (StructuredQuery), sql (capability), capabilities }` ·
  `FlagEvaluator { load(snapshot), evaluate(key, context) -> Resolution, bulk }` ·
  `WorkflowJournal { load, commit_step, add_event, take_event, set_output, size, delete }`.
  Each crate ships `conformance::run(engine)`; the fakes are in-memory implementations in the same crate, behind
  feature `fake`, with a controllable clock and fault injection (slow, fail-once, conflict).
- **`crates/contracts/mail`**: `MailTransport::send_as(&self, message, &SenderIdentity { domain, credentials:
  Option<SecretRef> }) -> Result<Sent, MailError>` (default `Unsupported`); the SMTP and API transports implement it.
- **`crates/contracts/deploy`**: `Process.bindings: Vec<ResolvedBinding>`, `Process.egress: Option<Egress>`; capability
  `bindings { gateway: bool, transports: ["socket","tcp"], engines[] }` reported by the agent.

## 3. Programs and consumers (H02)

| Name | Kind | Steps |
|---|---|---|
| `<plugin>.provision` | program per store (group `resource-lifecycle`, `Queue`) | `backing` (ensure the system resource through `Resources`, wait `running`) → `schema` (`bindings.admin migrate`) → `publish` (bump gateway versions) → `ready`; `on_fail` → condition `BackingUnavailable` |
| `bindings.reconcile` | reconcile helper per (target, environment, ref) | compute `GatewayState` → compare `state_hash` → `bindings.apply` → wait for the ack → record `applied_version`; `checkup` on every release pointer move, store change, flag change, token change and every 5 minutes |
| `bindings.on_release` | consumer of release pointer events (H10) | upsert or delete `grants`; signal `bindings.reconcile` |
| `blobs.generation` | program per (store, release) | `create` → `fill` (wait for the build upload, H11) → `ready`; `blobs.prune` consumes release pruning and deletes generations outside `Releases::keep_set` |
| `workflows.instance` | program per instance (lane `tenant`, `listed: false`, group `workflow-instance`) | `admit` (running count under `max_running`, else wait on semaphore `slot`) → `turn` (send `workflow.turn` with the idempotency key) → `await` (`Wait` until the turn deadline; semaphores `turn_done`, `event`, `cancel`, `pause`) → `sleep` or `wait_event` (`Wait { until }`) → `turn` … → `Done`; `on_cancel` → journal marked `terminated` |
| `workflows.on_turn` | consumer of node event `workflow.turn_done` | store counters on the instance row; signal `turn_done` |
| `workflows.expire` | schedule hourly | delete ended instances past retention (journal through `bindings.admin`) |
| `appmail.verify` | program per domain; schedule daily | DNS checks through `crates/contracts/dns`; conditions `DkimMissing`, `MxMissing` |
| `appmail.send` | job per outbound message (from node event `appmail.outbound`) | sign → `send_as` → status event → acknowledge to the gateway; three attempts, then `failed` |
| `bindings.usage` | consumer of node event `bindings.usage`; schedule hourly | upsert `usage_hours`; emit `PrimitiveOperations` usage events (id `prim:<store>:<hour>:<counter>`) |
| `previews` hook | called by H12's `previews.reconcile` step `instances` | per store: `fresh` → provision; `copy` → `bindings.admin copy` (capped); `shared` → grant on the template store |

## 4. The gateway and the agent

- **Process:** `ever-node gateway --state /run/ever/gw/<env8>/state.json --socket /run/ever/gw/<env8>/bindings.sock`
  (binary name per H04 Q-H04-1), container `ever-gateway-<env8>` (labels `ever.kind=gateway`, `ever.environment`),
  256 MiB, non-root, read-only root; listeners: the socket (bound workloads), `:7717` (token, internal), `:7718`
  (store tokens, public route), `:25` (SMTP, only with inbound routes). The agent writes `state.json` (no secret
  inside) and leases the backing credentials with H09's `config.lease` for the gateway as a platform process.
- **Request path:** authenticate (identity token, or a runtime process's per-generation key, or a store token) → look up the grant by
  `(resource, release, binding)` → check access mode and prefix → limits (token buckets per store and per caller) →
  engine → count. Engines keep one pool per backing (≤ 8 connections). Errors are problem documents with stable codes.
- **Data API** (`/v1/<BINDING>` prefix; public endpoint uses `/v1` on the store's host):
  `kv`: `GET|PUT|DELETE /kv/{key}`, `GET /kv?prefix&limit&cursor`, `POST /kv:get-many` ·
  `blob`: `GET|HEAD|PUT|DELETE /blob/{key}` (`Range`, `If-Match`, `If-None-Match`), `GET /blob?prefix&delimiter`,
  `POST /blob:copy` · `queue`: `POST /queue:send`, `:send-batch`, `:pull`, `:ack` ·
  `workflow`: `POST /workflow/instances`, `GET /workflow/instances/{id}`, `POST …/{id}:event|pause|resume|terminate|
  restart`, and for the SDK inside a turn `GET …/{id}/journal`, `POST …/{id}/steps/{seq}` ·
  `vector`: `POST /vector:upsert|query|get|delete`, `GET /vector` · `analytics`: `POST /analytics:write|query` ·
  `flags`: `POST /ofrep/v1/evaluate/flags[/{key}]` · `email`: `POST /email:send`.
- **Background loops** (each under an advisory lock in the backing, so several gateways cooperate): key expiry sweep
  (1 min), queue expiry and dead-letter moves (10 s), queue dispatchers (one task per push consumer; `LISTEN` on the
  queue channel with a 1 s poll fallback; invokes H43's `Invocations` protocol or HTTP), dataset flush (1 s), usage
  flush to the agent (1 min), `kv` cache invalidation listener, the bucket self-test before first use of `objects`.
- **Agent** (`crates/runner-agent`): module `bindings` starts and replaces the gateway through H05's engine provider
  (a state change is a hot reload over the socket; an image change is a rolling replace), mounts the socket into bound
  containers, adds `EVER_ONE_BINDINGS_*`, forwards `bindings.apply|admin`, relays `bindings.usage`, `workflow.turn_done`
  and `appmail.outbound` (chunks ≤ 256 KiB, acknowledged). Clusters: `k8s-render` emits the Deployment, Service,
  NetworkPolicy and a Secret with the leased backing credentials; H07's in-cluster agent forwards the commands.

## 5. Frontend

`packages/sdk/one-bindings`: transport (unix socket through `node:http` `socketPath`, or `fetch`), handle classes per
kind, `workflows` entry, generated types. `packages/plugins/bindings` (Bindings tab, Stores page, limits view, token
dialog) and one package per primitive (spec decision 33), all live on their topics and lazy-loaded.

## 6. Tests

Unit: binding validation and resolution matrix, grant hashing, flag rule table, rollout bucketing (10,000 keys, only
forward moves), structured-query compiler for both dataset engines, DKIM signing vectors, token verification matrix.
Conformance: every engine trait against its fake and its real engine (PostgreSQL with the vector extension and a
ClickHouse container in the node sandbox; `objects` against H34's fake and, with H34, its gateway; `fs` on tmpfs).
Integration on real Postgres: provisioning programs with crash injection, `workflows.instance` with the `ProgramHarness`
(kill at every label), lanes, grant lifecycle over deploy, rollback and promote, release-scoped generations,
planted-value scans over every `p_*` schema and the outbox. Node sandbox: socket and TCP transports, link partition, two
gateways on one queue, gateway restart mid-batch. E2E: scenario 1 of the spec with H43's fake runtime and its real one;
console pages with axe and keyboard checks.

## 7. Phases

1. Contract, binding kinds `database`, `service`, `network`, resolver, workload fields, manifest block (A-H44-1, 2, 3).
2. Gateway skeleton, grants, tokens, agent and cluster delivery, SDK transport (A-H44-4, 5).
3. Backing provisioning and `kv` (A-H44-6, 7). 4. `queue` with push and pull (A-H44-10).
5. `blob-store` and release-scoped generations (A-H44-8, 9). 6. `workflow` on H02 with lanes (A-H44-11, 12, 13).
7. `vector-index` and `dataset` (A-H44-14, 15). 8. `flag-set` and `mail-domain` (A-H44-16, 17).
9. Previews, backups, export, limits, counters and quotas (A-H44-18, 20, 21, 22).
10. Network binding fallback, public endpoints, surfaces, console, docs (A-H44-19, 23).
