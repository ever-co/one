# Plan H40: traffic management

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model

```sql
-- p_traffic
CREATE TABLE p_traffic.tracks (                          -- trk_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT NOT NULL,
  resource_id TEXT NOT NULL, ref_key TEXT NOT NULL DEFAULT '', release_id TEXT NOT NULL,
  role TEXT NOT NULL CHECK (role IN ('stable','candidate','tagged','standby')),
  state TEXT NOT NULL CHECK (state IN ('staging','live','draining','retired')),
  tag TEXT, host TEXT, replicas JSONB NOT NULL DEFAULT '{}',           -- process → count, written by the share function
  members JSONB NOT NULL DEFAULT '[]',                                 -- per pool-set member: target, state, ready
  deployment_id TEXT, expires_at TIMESTAMPTZ, created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  retired_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX tracks_one_weighted ON p_traffic.tracks (resource_id, ref_key, role)
  WHERE state <> 'retired' AND role IN ('stable','candidate','standby');
CREATE UNIQUE INDEX tracks_tag ON p_traffic.tracks (resource_id, ref_key, tag) WHERE state <> 'retired' AND tag IS NOT NULL;
CREATE UNIQUE INDEX tracks_host ON p_traffic.tracks (host) WHERE state <> 'retired' AND host IS NOT NULL;
CREATE TABLE p_traffic.assignments (
  resource_id TEXT NOT NULL, ref_key TEXT NOT NULL DEFAULT '', workspace_id TEXT NOT NULL, environment_id TEXT NOT NULL,
  version BIGINT NOT NULL DEFAULT 1, stable_bp INT NOT NULL DEFAULT 10000, candidate_bp INT NOT NULL DEFAULT 0,
  seed BYTEA NOT NULL, sticky JSONB NOT NULL, match JSONB NOT NULL DEFAULT '[]', pools JSONB,   -- policy, weights, drained
  hold JSONB, updated_by TEXT, updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  CHECK (stable_bp + candidate_bp = 10000), PRIMARY KEY (resource_id, ref_key)
);
CREATE TABLE p_traffic.history (                         -- tra_…; kept 180 days
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, resource_id TEXT NOT NULL, ref_key TEXT NOT NULL, version BIGINT NOT NULL,
  kind TEXT NOT NULL,                                    -- stage, shift, promote, rollback, abort, tag, hold, drain, …
  before JSONB, after JSONB, ramp_id TEXT, gate JSONB, actor TEXT, at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX history_resource ON p_traffic.history (resource_id, at DESC, id DESC);
CREATE TABLE p_traffic.ramps (                           -- rmp_…
  id TEXT PRIMARY KEY, resource_id TEXT NOT NULL, ref_key TEXT NOT NULL, track_id TEXT NOT NULL, deployment_id TEXT,
  plan JSONB NOT NULL, step INT NOT NULL DEFAULT 0, state TEXT NOT NULL CHECK (state IN
    ('staging','shifting','baking','waiting','paused','promoted','aborted')), step_started_at TIMESTAMPTZ,
  last_gate JSONB, program_id TEXT, started_at TIMESTAMPTZ NOT NULL DEFAULT now(), ended_at TIMESTAMPTZ
);
CREATE TABLE p_traffic.overrides (                       -- rov_…; the token itself is never stored
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, resource_id TEXT NOT NULL, release_id TEXT NOT NULL, key_id TEXT NOT NULL,
  minted_by TEXT NOT NULL, minted_with TEXT, expires_at TIMESTAMPTZ NOT NULL, revoked_at TIMESTAMPTZ
);
CREATE TABLE p_traffic.keys (                            -- one active and one previous per environment
  id TEXT PRIMARY KEY, environment_id TEXT NOT NULL, public_key BYTEA NOT NULL, private_sealed TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('active','previous','retired')), created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE p_traffic.edge_generations (                -- last 20 per node, pruned on insert
  node_id TEXT NOT NULL, generation BIGINT NOT NULL, state_hash TEXT NOT NULL, effective_hash TEXT, director_hash TEXT,
  provider_version TEXT, cause JSONB, result TEXT NOT NULL, error TEXT, applied_at TIMESTAMPTZ,
  PRIMARY KEY (node_id, generation)
);
CREATE TABLE p_traffic.edge_upgrades (                   -- eup_…
  id TEXT PRIMARY KEY, node_id TEXT NOT NULL, fleet_id TEXT, from_image TEXT NOT NULL, to_image TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('preflight','swap','gate','committed','rolled_back','failed')),
  gate JSONB, error TEXT, started_at TIMESTAMPTZ NOT NULL DEFAULT now(), ended_at TIMESTAMPTZ
);
```

Pool health is not stored per probe: the last report per (resource, member) lives in `tracks.members` and the `pools`
column. `trk_`, `rmp_`, `rov_`, `eup_` are registered in `ObjectResolvers`. Quotas of spec decision 47 are declared at
`init`. Key pairs: Ed25519, private half sealed in `secrets-ever`, rotated every 90 days by `traffic.rotate_keys` (new
`active`, old `previous` until the longest token expires).

## 2. Contracts

- **`deploy::workload`** (all `#[serde(default, skip_serializing_if = …)]`): `Workload.middleware: Option<Middleware {
  function, r#match: Vec<String>, on_error: Fail|Bypass, cpu_ms, timeout_ms }>`; `Route.replay: Option<RouteReplay {
  to: Vec<ReplayTarget>, max_body_bytes, max_hops, cache }>`; `Route.realtime: Option<RouteRealtime { … }>`.
  `Workload::problems`: the function exists in the same trust domain; replay and `Route.cache` exclude each other;
  realtime needs an HTTP route.
- **`deploy::tracks`** (new): slot `Tracks` over `TracksProvider { live(resource, ref_key) -> Vec<TrackRef { release,
  role, state, tag }>; shares(resource, process, n) -> Vec<TrackShare { release, replicas }>; stage(StageRequest) ->
  TrackId; retire(track, reason); on_ready(track, member, ready) }` (empty slot: one stable track, share = n). Slot
  `ReleasePointers` over H10's provider: `set(&mut PgConnection, PointerMove { resource, release, cause:
  Promote|InstantRollback|Cutover, actor, deployment }) -> DeploymentId`.
- **`deploy::workload_target`**: `stage_track(cx, target, subject, TrackSpec { release, workload, replicas }, key)`,
  `retire_track(cx, target, subject, release, drain, key)` (default `Unsupported`); `ScaleRequest.track:
  Option<ReleaseId>`; `ProcessObserved.track`; `Capabilities.traffic: Option<TrafficCaps>`. Reported: `node` and
  `node-pool` everything; `kubernetes` native `{ tracks, split: weight, match: [header, query] }`, everything but the
  upgrade with the cluster director; `gitops`, `zero-runtime`, `vm-host` none; `fake` configurable.
- **`resources`**: `deploy.traffic { mode, ramp, sticky, r#match, rollback_window_seconds, drain_seconds,
  on_new_deploy, release_urls { access } }` in `deploy.schema.json`; `Placement.also: Vec<PlacementMember>`.
- **`edge`**: `HttpRoute.tracks: Vec<RouteTrack { release, upstreams }>` (the origin listener matches
  `X-Ever-Route-Release`), `.director: Option<DirectorRoute { features, on_down: Pass|Fail }>`, `.hold:
  Option<RouteHold { until, max_held, health_paths }>`, `.release_host: Option<ReleaseId>`; `L4Route.tracks`;
  `Upstream::Director { endpoint }`, `Upstream::Peer { pool, endpoints }`; `EdgeState.director:
  Option<DirectorState>`, `.peers`. Module `director`: `trait Stage { fn id(); async fn on_request(&self, cx: &mut
  RequestCx) -> StageOutcome { Continue, Respond(Response), Forward(Target) }; async fn on_response(..) }`, a fixed
  stage order constant (`rules`, `access`, `release`, `pool`, `middleware`; response: `replay`, `hold`),
  `DirectorTable { version, assignments, keys, match, replay, pools, functions, stages: BTreeMap<StageId, Bytes> }`
  (H41 puts its tables under its stage ids). Module `release`: `choose(ChooseInput) -> Choice`, `bucket(seed, key) ->
  u16`, the override token codec. `EdgeProvider` gains `effective_config()`, `version()`, `prepare(image)`, `swap()`,
  `restore()` (defaults `Unsupported`). Slot `EdgeParts { route_parts(target, resource) ; director_table(target) }`.
  Constants: header names of spec decisions 11, 13, 24, 27–28, 32–33, 37; peer port 7443.
- **`node-proto`** (advertised in `hello` as `tracks`, `director`, `edge.lifecycle`, `hold`, `peers`): `apply.tracks[]
  { release, processes[] }`; `director.apply`; `route.hold`; `edge.status`, `edge.upgrade { image, gate }`,
  `edge.recover`; frames `edge.status`, `peer.health { resource, member, ready, at }`.
- **`functions`** (H43's contract crate): invocation mode `middleware` in the internal protocol; `MiddlewareVerdict`
  parser shared by the director and the fake.
- **Fakes:** `edge-fake` runs the same `director` crate in memory with a scripted provider (configurable faults:
  refuse a generation, drift, fail the upgrade gate, peer down); `workload-fake` gains tracks with start-time and
  readiness profiles; `functions` fake driver answers scripted middleware verdicts.

## 3. Programs and consumers (H02)

| Name | Kind | Steps |
|---|---|---|
| `deployments.pipeline` (H10, changed) | existing program | `rollout` step branches on `deploy.traffic.mode`: `none` unchanged; else `stage` (`Tracks::stage`, wait `live`) → `cutover` edit, or child `traffic.ramp`, or end `staged` |
| `traffic.stage` | program per track; group `resource-lifecycle`, `Queue` | `admit` (quota, capability, capacity plan) → `stage_track` on every member → wait ready (rollout timeout) → `host` (release URL, DNS, certificate through H06) → `live`; `on_fail` → `retire` |
| `traffic.ramp` | program per ramp; semaphores `advance`, `pause`, `resume`, `abort`, `cancel` | per step: `capacity` → `shift` (assignment edit, `director.apply`, wait node acks or 10 s) → `bake` (gates every 15 s) → next; `promote` (edit + `ReleasePointers::set` in one transaction) → `standby`; `on_fail`/`abort` → `abort` edit → `traffic.retire` |
| `traffic.retire` | program per track | weight is 0 (assert) → `drain_seconds` → `retire_track` on every member → release host, DNS, quota → `retired` |
| `traffic.standby_expire`, `traffic.tags_expire` | schedules every minute | retire standbys past the window and tags past `expires_at` |
| `traffic.pools` | reconcile per resource with a pool set | read `peer.health` and readiness → member states → DNS publication (H26, H06 `dns.sync`) → director pool table; `drain`/`undrain` signals |
| `traffic.edge_upgrade`, `traffic.edge_fleet_upgrade` | program per node; parent per pool or installation | window gate (H02) → drain edge (pool) → `edge.upgrade` (the agent runs preflight, swap, gate, commit or restore and reports each step) → undrain; the parent stops at the first `rolled_back` |
| consumers | durable | release and pointer events (stable track follows the pointer); resource deleted (retire all, purge); `edge.status` frames (generation rows, drift and `apply_failed` events); H38 scale events (recompute shares) |
| `traffic.rotate_keys`, `traffic.prune` | schedules | key rotation every 90 days; history older than 180 days, retired tracks older than 30 days |

Every assignment edit goes through one function, `assignments::edit(tx, resource, f)`: lock the row, apply `f`, check
the invariants (sum, roles, live tracks), bump `version`, write history, audit and outbox, enqueue `director.apply`
for the nodes that serve the resource.

## 4. Edge and runtime

- **Director** (`crates/edge-director`, T2; binary entry `ever-one director`; `hyper` server and client on
  `/run/ever-one/director.sock`, the peer listener on `:7443` with `rustls`; tables in `arc_swap::ArcSwap`): per
  request `RequestCx { head, client, route, release: Option<Choice>, pool, body: BodyHandle }` passes the stage list;
  the body is streamed, and teed to a spool only when the route has `replay`. Control socket
  `/run/ever-one/director-ctl.sock` to the agent: `table(version)`, `ack`, counters, peer health. A watchdog thread
  aborts the process when the accept loop does not turn for 5 s (the agent restarts it). Sockets
  are inherited on update; the old process drains ≤ 30 s. State that must survive a restart (holds, replay cache is
  not kept, upgrade step) is in `/var/lib/ever-one/director/`.
- **`edge-caddy`**: three servers: public (`:80`, `:443`, HTTP/3), **inner** (`/run/ever-one/edge-inner.sock`: the
  route's H06 handlers and `Upstream::Cache`), **origin** (H39's socket). A director route's public handler is
  `reverse_proxy` to the director socket with a fallback route for `on_down`: `pass` → the inner socket with
  `X-Ever-Route-Release` unset, `fail` → static `503`. Tracks: one `reverse_proxy` handler per track on the origin
  server, matched by header `X-Ever-Route-Release`; release hosts set the header from the host matcher. Upgrade:
  `prepare` starts container `ever-edge-next` with the admin socket only; `swap` loads the public listeners in it (the
  provider binds with port reuse), then `POST /stop` grace on the old; `restore` reverses; `effective_config` = `GET
  /config/` normalised (sorted keys, volatile fields dropped). Option names are confirmed against the pinned provider
  version at build time; if port reuse is not available there, the single-node swap falls back to a listener-socket
  hand-over by the agent (the provider started with inherited descriptors).
- **Agent**: module `director` (supervision, table hand-off, acks into `edge.status`), `edge_lifecycle` (hashes, the
  60 s drift loop, the upgrade state machine persisted in `edge-upgrade.json`), `peers` (5 s probes, health frames);
  `target-node` names containers `<resource>-<process>-<rel8>-<n>` (H05's naming already carries the release
  generation; the track makes it explicit) and applies the two drain classes.
- **Kubernetes** (`k8s-render`): per track `Deployment` and `Service` with label `one.ever.co/release`; native
  `HTTPRoute` rules: one rule per `match[]` entry and per release host with a single backend, then the default rule
  with two weighted `backendRefs`; cluster director: `Deployment` and `Service ever-one-director` in
  `ever-one-system`, route backends → that Service, the director's upstreams → the track Services; NetworkPolicy
  ingress from pods labelled `one.ever.co/component=director`.
- **Functions** (H43's router module): requests with `ever-invoke-mode: middleware` skip the unit's own route table,
  run under the middleware limits and return the verdict headers unchanged.

## 5. Frontend (`packages/plugins/traffic`)

`resourceTabs` entry `traffic` (kinds `app`, `stack`, `service`, `site`, `function`, `zero-site`, `tenant-instance`):
`SplitBars` (two releases, live weights, requests, errors, p95), `RampTimeline` (steps, bake clock, gate chips),
`TrackList` (URL, tag, expiry, Copy override), `PoolMap`, `HoldBanner`; `resourceActions` Promote, Roll back now,
Abort, Hold; `PlanPreview` additions (extra instances of a split); `EdgeCard` on server pages; the policy editor is a
form over `deploy.traffic` saved through `resources.update`. Live on `traffic:<workspace>`.

## 6. Tests

- **Unit:** `choose` and `bucket` against a reference (`proptest`), monotonic keys, the token codec, the share
  function (largest remainder, minimum 1), the gate evaluator on recorded series, the replay parser and cache, the
  middleware verdict parser, the upgrade state machine on a fake clock.
- **Integration (real Postgres;** `workload-fake`, `edge-fake`, functions fake, `metrics-fake`): spec scenarios 1–8;
  crash injection at every step of `traffic.stage`, `ramp`, `retire`, `edge_upgrade` (`ProgramHarness`); invariants of
  `assignments::edit` under concurrent edits; quotas; approvals at promote.
- **Conformance:** the `edge` suite adds T1 track groups, T2 internal-header stripping, T3 director `pass`, T4
  director `fail`, T5 weights, T6 stickiness across nodes, T7 override, T8 match rules, T9 release host, T10 pin order
  with the cache service, T11–T13 middleware verdicts, limits and failure, T14–T16 replay targets, failure and cache,
  T17 hold, T18–T19 peer forward and loop refusal, T20 L4 split, T21 generation hash and refusal, T22 drift, T23
  upgrade commit, T24 upgrade restore; `compute-conformance` adds K1 stage and retire a track, K2 scale a track, K3
  two drain classes (each gated by the capability key). Both run on fakes and on `edge-caddy` / `target-node` in
  `node-sandbox`.
- **End to end:** `node-sandbox` (one node; two 2-node pools for scenario 7), `kube-sandbox` (native and cluster
  director); console (start a ramp → timeline → abort → roll back now; axe and keyboard).
- **Load:** `ever-one loadtest traffic` (A-H40-19) nightly, with the results recorded; `loadtest realtime` in phase
  B.

## 7. Phases

1. Contracts, schema, plugin skeleton, the director crate with `release` on the fake (A-H40-1, 2, 3).
2. Tracks on nodes, the director in `edge-caddy`, assignments, `cutover`, promote, instant rollback (A-H40-4, 7, 18).
3. Ramps and gates; overrides, match rules, release URLs; the H39 pin order (A-H40-5, 6, 8, 9).
4. Middleware (A-H40-10).
5. Replay and request holds (A-H40-11, 12).
6. Pool sets and peers (A-H40-13).
7. Generations, drift, upgrades (A-H40-14, 15).
8. Protocols and L4, Kubernetes (A-H40-16, 17).
9. Surfaces, console, load test, docs `docs/platform/traffic.md` (A-H40-19, 21).
10. Phase B: realtime connection holding (A-H40-20).
