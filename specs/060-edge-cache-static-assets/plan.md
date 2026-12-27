# Plan H39: edge cache, static assets and images

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model

```sql
-- p_cache (control data only: no response body, no tag text outside purges.request)
CREATE SEQUENCE p_cache.purge_seq;                       -- one order for the installation
CREATE TABLE p_cache.purges (                            -- cpg_…; kept 30 days, then counted into analytics
  id TEXT PRIMARY KEY, seq BIGINT NOT NULL UNIQUE DEFAULT nextval('p_cache.purge_seq'),
  workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT NOT NULL, ref_key TEXT NOT NULL DEFAULT '',
  resource_id TEXT, release_id TEXT, mode TEXT NOT NULL CHECK (mode IN ('invalidate','delete')),
  kind TEXT NOT NULL CHECK (kind IN ('tags','prefixes','urls','everything')), request JSONB NOT NULL,   -- ≤ 100 selectors
  origin TEXT NOT NULL CHECK (origin IN ('action','binding','hook','deploy','program')), origin_node TEXT,
  actor TEXT, nodes_total INT NOT NULL DEFAULT 0, nodes_applied INT NOT NULL DEFAULT 0,
  status TEXT NOT NULL DEFAULT 'sending' CHECK (status IN ('sending','applied','partial')), created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX purges_scope ON p_cache.purges (environment_id, ref_key, seq);
CREATE TABLE p_cache.tags (                              -- the durable tag index: latest sequence per tag
  environment_id TEXT NOT NULL, ref_key TEXT NOT NULL DEFAULT '', tag_hash BYTEA NOT NULL,   -- first 16 bytes of SHA-256
  seq BIGINT NOT NULL, mode TEXT NOT NULL, PRIMARY KEY (environment_id, ref_key, tag_hash)
);                                                       -- ≤ 1,000,000 rows per environment; beyond it the oldest fold into scopes.floor_seq
CREATE TABLE p_cache.scopes (environment_id TEXT, ref_key TEXT NOT NULL DEFAULT '', everything_seq BIGINT NOT NULL DEFAULT 0,
  floor_seq BIGINT NOT NULL DEFAULT 0, PRIMARY KEY (environment_id, ref_key));
CREATE TABLE p_cache.nodes (                             -- one row per node running a cache service
  target_id TEXT NOT NULL, node_id TEXT NOT NULL, applied_seq BIGINT NOT NULL DEFAULT 0, linked BOOLEAN NOT NULL DEFAULT false,
  role TEXT NOT NULL DEFAULT 'edge' CHECK (role IN ('edge','upper','bindings')), store JSONB,   -- budgets, used bytes, entries
  seen_at TIMESTAMPTZ, PRIMARY KEY (target_id, node_id)
);
CREATE TABLE p_cache.hooks (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, environment_id TEXT NOT NULL, label TEXT NOT NULL,
  secret_hash TEXT NOT NULL, allowed JSONB NOT NULL DEFAULT '{}', last_used_at TIMESTAMPTZ, created_by TEXT,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), revoked_at TIMESTAMPTZ);
CREATE TABLE p_cache.regeneration (                      -- only failing keys: (resource, key hash) → failures, next try, last error name
  resource_id TEXT NOT NULL, key_hash BYTEA NOT NULL, release_id TEXT NOT NULL, failures INT NOT NULL, last_error TEXT,
  next_at TIMESTAMPTZ, updated_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (resource_id, key_hash));
CREATE TABLE p_cache.settings (scope_kind TEXT NOT NULL CHECK (scope_kind IN ('installation','target','pool','node')),
  scope_id TEXT NOT NULL DEFAULT '', memory_mib INT, disk_gib INT, upper_tier TEXT, unlinked_policy TEXT, updated_by TEXT,
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (scope_kind, scope_id));
CREATE TABLE p_cache.usage_hours (resource_id TEXT, hour TIMESTAMPTZ, detail TEXT, requests BIGINT, bytes BIGINT,
  emitted_at TIMESTAMPTZ, PRIMARY KEY (resource_id, hour, detail));

-- p_assets (addresses and counts; blobs and manifests live in the engine)
CREATE TABLE p_assets.sets (                             -- aset_…; immutable after 'ready'
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, resource_id TEXT NOT NULL,
  manifest_digest TEXT NOT NULL, engine TEXT NOT NULL CHECK (engine IN ('objects','fs','fake')), location JSONB NOT NULL,
  files INT NOT NULL, bytes BIGINT NOT NULL, rules JSONB NOT NULL DEFAULT '{}',   -- counts of redirect and header rules
  findings JSONB NOT NULL DEFAULT '[]', status TEXT NOT NULL CHECK (status IN ('ready','deleting')),
  build_id TEXT, created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX sets_digest ON p_assets.sets (project_id, manifest_digest) WHERE status = 'ready';
CREATE TABLE p_assets.uploads (                          -- aup_…; swept 60 minutes after creation
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL, resource_id TEXT NOT NULL, manifest_digest TEXT NOT NULL,
  files INT NOT NULL, bytes BIGINT NOT NULL, missing INT NOT NULL, received INT NOT NULL DEFAULT 0,
  grant_subject TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'open', expires_at TIMESTAMPTZ NOT NULL
);
CREATE TABLE p_assets.release_sets (release_id TEXT PRIMARY KEY, resource_id TEXT NOT NULL, set_id TEXT NOT NULL,
  current_until TIMESTAMPTZ);                            -- filled from release and pointer events; drives retention
CREATE TABLE p_assets.stores (project_id TEXT PRIMARY KEY, engine TEXT NOT NULL, location JSONB NOT NULL,
  blobs BIGINT NOT NULL DEFAULT 0, bytes BIGINT NOT NULL DEFAULT 0, gc_at TIMESTAMPTZ);

-- p_imaging
CREATE TABLE p_imaging.usage_hours (resource_id TEXT, hour TIMESTAMPTZ, transforms BIGINT, cpu_ms BIGINT, failed BIGINT,
  managed BOOLEAN NOT NULL, emitted_at TIMESTAMPTZ, PRIMARY KEY (resource_id, hour));
```

Engine layout (bucket or directory, per project): `b/<hh>/<sha256>` blobs, `m/<set id>.json.zst` manifests, `u/<upload>/…`
staging. Ids `cpg_`, `cph_`, `aset_`, `aup_` are registered in `ObjectResolvers`. Quotas of spec decision 39 are declared
at `init`; without `billing` they are config defaults.

## 2. Contracts

- **`deploy::workload`** (all `#[serde(default, skip_serializing_if = …)]`; existing hashes hold):
  `Workload.assets: Option<AssetsRef { set, manifest_digest, serve: ServeOptions }>`; `Workload.prerenders:
  Option<PrerenderRef { index_digest, count, store }>` (the index is a blob, never inlined); `Workload.images:
  Option<ImagePolicy { widths, qualities, formats, remote: Vec<RemotePattern>, local, minimum_ttl, allow_svg, signed,
  aliases: Vec<ImageAlias { path, params }> }>`; `Workload.skew: Option<Skew { window_seconds, sources: Vec<PinSource
  { kind: Header|Query|Cookie, name }>, cookie, patterns, compute: AssetsOnly|Retain }>`; `Route.cache:
  Option<RouteCache { query: QueryKey, key: Vec<KeyPart>, bypass_cookies, behind_auth, allow_authorized, ttl_max,
  swr_default, sie_default, max_object_mib, stable_id, invalidate_grace_seconds, honour_client_no_cache,
  strip_cdn_header, expose_tags, ignore_tracking }>`. `Workload::problems` gains: `prerenders` needs `assets` or a
  routed origin; `skew.window_seconds` in range; ≤ 8 key parts; ≤ 50 remote patterns.
- **`edge`**: `HttpRoute.cache: Option<CacheRoute { scope, policy: RouteCache }>`, `.assets: bool`, `.skew: bool`,
  `.images: bool`; `Upstream::Cache { endpoint }`; `EdgeState.cache: Option<CacheState { resources: Vec<CachedResource
  { scope, current: ReleaseView, retained: Vec<ReleaseView> }>, settings, upper: Option<Endpoint> }>` with `ReleaseView
  { release_id, build_id, until, assets: Option<AssetView { set, manifest_digest, fetch: BlobSource, serve }>,
  prerenders: Option<PrerenderView>, images, skew, dispatch (H42), revalidate_token: SealedRef }`; `BlobSource::{ Objects { bucket,
  prefix, credentials: Lease }, One { base_url, token } }`. Pure functions shared by both providers and the service:
  `policy::storable(req, resp, route) -> Decision`, `policy::freshness(headers, route, now)`, `key::compute(…)`,
  `rules::match_redirect|match_headers`, `serve::resolve(manifest, path, opts) -> Resolved`, `pin::choose(…)`.
- **`assets`** (T1): `AssetEngine { put_blob(project, sha256, stream), has(project, hashes) -> Vec<bool>, get_blob,
  put_manifest, get_manifest, delete_blobs, list_blobs(cursor), source_for_nodes(project, ttl) -> BlobSource }`,
  registry `AssetEngines`; `AssetManifest { version: 1, files: BTreeMap<Path, FileEntry { h, s, t, immutable }>,
  redirects: Vec<RedirectRule>, headers: Vec<HeaderRule> }` (canonical JSON; its SHA-256 is `manifest_digest`);
  slot `AssetSets { for_release(release) -> Option<AssetsRef>, attach(build, set) }`; `conformance::run(engine)`.
- **Binding kinds** (H44 `BindingKinds`): `cache` (no target; access `read-write`, `purge`) and `assets` (no target;
  access `read`: `fetch(path | request)` from the caller's own release). Data API paths under `/v1/<NAME>/`:
  `entries/{key}` (GET, PUT, DELETE), `tags:state`, `purge`, `revalidate`; `assets/{path}`. H44's gateway proxies them
  to `/run/ever-one/cache-bind.sock` with the verified caller (resource, release, environment).
- **`node-proto`** (advertised in `hello` as `cache`, `assets`, `images`): `cache.purge { seq, scope, selector, mode }`
  (idempotent by `seq`), `cache.reset { scopes }`, `cache.explain { url } -> ExplainReport`; state `cache { applied_seq,
  store }`; events `cache.purge_request` (a purge made on the node, awaiting its sequence), `cache.stats` (per minute
  per resource and status), `cache.regeneration` (failing or recovered keys), `images.usage`.
- **Fakes:** `edge-fake` gains an in-memory cache built from the same pure functions (so E1–E17 run without sockets);
  `AssetEngine` `fake`; `image-transform` has a `stub` backend that returns sized solid-colour images for tests of
  everything but the codecs.

## 3. Programs and consumers (H02)

| Name | Kind | Steps |
|---|---|---|
| `cache.purge` | program per purge; group `cache-purge:<environment>`, `Queue` | `record` (done by the action in one transaction with the outbox event; upsert `tags` or `scopes`) → `fanout` (`cache.purge` to every row of `nodes` whose target serves the scope) → `collect` (acknowledgements up to 10 s; `nodes_applied`) → `settle` (`applied` or `partial`; unlinked nodes are left to `cache.node_sync`) |
| `cache.node_sync` | reconcile per node; wakes on link up, on `partial`, every 5 min | read `applied_seq` → replay purges with a higher `seq` in order → more than 30 days behind: `cache.reset` for the node's scopes → update `nodes` |
| `cache.on_purge_request` | consumer of node event `cache.purge_request` | create the purge row (origin `binding`, `origin_node` already applied) and start `cache.purge` for the other nodes |
| `cache.on_release` | consumer of release and pointer events | compile `CacheState` for the targets of the resource; signal `edge.apply`; on a promote start the `_render` build-object copy |
| `cache.stats_roll` | consumer of `cache.stats`; hourly schedule | upsert `usage_hours`; emit `CacheRequests` once (`emitted_at`) |
| `assets.sweep` | schedule every 10 min | expire open uploads; delete their staging objects |
| `assets.on_release` | consumer of release and pointer events | upsert `release_sets`; set `current_until` when a release stops being current |
| `assets.gc` | program per project, daily; exclusive with uploads of the project by an advisory lock on `complete` | `mark` (sets of kept or in-window releases and open uploads) → `sweep` (delete sets outside, then blobs unreferenced for 7 days, in pages) → `record` |
| `imaging.usage_roll` | consumer of `images.usage`; hourly | upsert; emit `ImageTransforms` and `ImageTransformCpuMs` (`managed` decides the price) |

`assets.uploads.complete` is an action, not a program: it holds the upload row lock, verifies, writes the manifest and
commits the set with its outbox event.

## 4. Edge, agent and runtime

- **The cache service** (`crates/edge-cache`, `hyper` server and client): listens on `/run/ever-one/cache.sock` (from
  the provider), `<mesh address>:7420` (lower tiers), `/run/ever-one/cache-bind.sock` (the gateway) and a control
  socket for the agent (state, purges, explain). Pipeline per request: `pin::choose` → forced redirects → `serve::resolve`
  against the manifest → image alias → redirects → `key::compute` → store lookup → sequence check → hit, stale or
  single-flight fetch through `/run/ever-one/origin.sock` with `X-Ever-Origin: <route key>` and
  `X-Ever-Origin-Release: <release id>`. Bodies stream to the client and the store at once.
- **Store**: `redb` tables `entries` (ordered by scope, host, path; key hash → meta: stamps, expiry, tags, body hash,
  variants), `tags`, `scopes`, `pending_purges` (10 min), `blobs` (reference counts); body files under `bodies/<hh>/`;
  asset blobs under `assets/<hh>/` with pins per release; manifests and prerender indexes as memory maps
  (path → 32-byte hash, size, flags). A background task evicts, expires and compacts.
- **Regeneration**: a bounded queue per resource (4 workers); conditional write to `_render` through the gateway's
  blob engine (`onlyIfMatch`); groups replaced in one batch.
- **`edge-caddy`**: a second server on `unix//run/ever-one/origin.sock` whose routes are keyed by `X-Ever-Origin` and
  hold the public routes' upstream handlers; public routes with an H39 feature end in `reverse_proxy` to the cache
  socket with `X-Ever-Route` set and client copies of every `X-Ever-*` internal header removed; `flush_interval -1` (no
  buffering). Option names are confirmed against the pinned provider version at build time.
- **Image worker** (`ever-one image-worker`): a pool started by the cache service; a socketpair protocol
  (`Transform { source bytes, params }` → `Output { bytes, format, width, height, cpu_ms }`); no network namespace,
  `seccomp` filter, `RLIMIT_AS` 512 MiB, killed at 10 s of CPU. Links `libwebp`, `libavif` and `dav1d` statically.
- **Agent**: supervises both processes; forwards commands, state and events; fetches manifests and prefetches blobs
  during a rollout and reports `assets_ready`; leases blob-source credentials (H09) and renews them at half-life.
- **Kubernetes** (`k8s-render`): `Deployment` and `Service ever-one-cache` (the same binary; control peer = the
  cluster agent), an optional `PersistentVolumeClaim`, a headless Service for per-pod purges; per cached route the
  backend reference switches to `ever-one-cache` and the origin call goes to the workload's Service with the
  function header or to `ever-one-activator`; a NetworkPolicy admits the cache pods to the workloads.

## 5. Frontend

`packages/plugins/cache`: `resourceTabs` entry `cache` (`CacheAnalytics` on kit `TimeChart`, `PrerenderList`,
`PurgeForm`, `PurgeHistory` live on `cache:<workspace>`, `ExplainUrl`); node rows in pool and node pages (store size,
`behind`). `packages/plugins/assets`: `releaseTabs` entry `assets` (`AssetTree`, `RuleList`, `SetDiff`).
`packages/plugins/imaging`: `ImagesCard` with `TransformTest`. Each form shows its CLI line.

## 6. Tests

- **Unit:** `policy`, `freshness`, `key`, `rules`, `serve::resolve`, `pin::choose` against RFC 9111 and fixture tables
  (`proptest`: a stored response is never served across a `Vary` or key-part difference); the sequence rule under
  interleavings of fetch, purge and store; LRU budgets; manifest canonicalisation; `_redirects` and `_headers` parsers
  with line-numbered errors; image parameter validation and negotiation.
- **Integration (real Postgres;** `edge-fake`, `AssetEngine` fake, `workload-fake`): purge fan-out, replay and reset
  with crash injection at every step of `cache.purge` and `cache.node_sync` (`ProgramHarness`); upload races; `assets.gc`
  against generated release histories; promote copies build objects only; planted-value scan of every `p_*` schema.
- **Conformance:** the `edge` suite on `edge-fake` and on `edge-caddy` with the service (`edge-sandbox`): E1 explicit
  freshness only, E2 header precedence and stripping, E3 the never-stored set, E4 stale-while-revalidate with one
  background fetch, E5 stale-if-error with the origin down, E6 `Vary` and custom key parts, E7 release in the key and
  the stable id, E8 tags and both purge modes, E9 a purge during a fetch in flight, E10 collapsing and pass-through,
  E11 status headers, E12 an asset with zero upstream connections and no wake, E13 ranges and conditional requests,
  E14 serving modes, E15 rule files and precedence, E16 pin, window and the skew header, E17 image negotiation and
  allow-lists; the
  `assets` kit on `fake`, `fs` and `objects` (H34's fake and the SeaweedFS container); `compute-conformance` adds C1
  cached route survives a rollout, C2 asset set served with zero instances, C3 fallback process on a target without
  the keys.
- **Codecs:** decode and encode round trips per format on a corpus (including truncated and hostile files; `cargo
  fuzz` targets for the worker protocol and parameter parser, run nightly); the worker's limits.
- **End to end:** `node-sandbox` (one node; a three-node pool with and without an upper tier), `kube-sandbox`; console
  (purge → history → explain; asset browser; axe and keyboard). **Load:** `ever-one loadtest cache` (A-H39-20) and
  the 50-node fan-out (A-H39-8), nightly, with the results recorded.

## 7. Phases

1. Workload and `edge` fields, pure functions, `edge-fake` cache, plugin skeletons (A-H39-1; E1–E11 on the fake).
2. The cache service on one node with `edge-caddy`: store, policy, collapsing, status headers (A-H39-3–6, 20).
3. Tags, purge, fan-out, replay, the `cache` binding's purge calls (A-H39-7, 8).
4. Assets: engines, upload protocol, manifests, serving modes, rule files, retention (A-H39-12–15).
5. Prerender entries, regeneration, the three slots, rollback and promote (A-H39-9–11).
6. Skew protection (A-H39-16). 7. Images and the worker (A-H39-17, 18).
8. Pools and the upper tier; Kubernetes; the fallback path (A-H39-9, 19).
9. Meters, surfaces, console, docs `docs/platform/edge-cache.md`, `static-assets.md`, `images.md` (A-H39-21, 22).
10. Later phase: partial prerendering (`cache.resume`).
