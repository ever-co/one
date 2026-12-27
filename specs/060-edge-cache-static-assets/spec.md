# Spec H39: Edge cache, static assets and images — a deploy needs no purge, an asset never wakes compute, and a page regenerates by tag within a second

**Parents:** [H06](../027-edge-domains-tls/spec.md) (the `edge` contract, routes, the per-node proxy),
[H01](../022-resource-model/spec.md) (immutable releases, workload, keep set), [H10](../031-releases-deployments/spec.md)
(pointer, rollback, promote), [H11](../032-builds-registry/spec.md) (artefact step, `static`),
[H34](../055-object-storage-kms/spec.md) (`ObjectService`), [H44](../065-bindings-app-primitives/spec.md) (bindings,
release-scoped blob stores), [H43](../064-functions/spec.md), [H38](../059-autoscaling-scale-to-zero/spec.md), H40
(splits), H42 (the build output that fills these objects); the H39 row of the [README](../hosting/README.md).

---

## 1. What this adds

Without H39 the edge only forwards: every byte of every response comes from a running workload. H39 puts a **cache
service** between the proxy and the workloads, a **versioned asset store** beside it, and three things built on both:
incremental regeneration, skew protection and an image endpoint. All of it works on one server with no service of ours.

| Piece | Where |
|---|---|
| **The cache layer of the `edge` contract**: `HttpRoute.cache`, `EdgeState.cache`, upstream kind `cache`, capability keys | `crates/contracts/edge` (additive); `edge-caddy`, `edge-fake` |
| **The cache service**: key, store, tags, purge, collapsing, asset lookup, release pin, image endpoint | new T2 crate `crates/edge-cache`; role `ever-one cache` of the agent binary; a Deployment on clusters |
| **Plugin `cache`**: purge log and fan-out, the tag index, regeneration state, purge hooks, analytics | `crates/plugins/cache` (`p_cache`) |
| **Plugin `assets`**: content-hashed store, upload protocol, a manifest per release, retention | `crates/plugins/assets` (`p_assets`); contract `crates/contracts/assets` (engines `objects`, `fs`, `fake`) |
| **Plugin `imaging`**: the image policy and its usage; the transformer in its own sandboxed process | `crates/plugins/imaging` (`p_imaging`); T2 crate `crates/image-transform`; `ever-one image-worker` |
| **Workload additions**: `Workload.assets`, `.prerenders`, `.images`, `.skew`, `Route.cache` | `crates/contracts/deploy::workload` (additive) |
| **Binding kinds `cache` and `assets`** (H44 reserved `assets` for this spec) | registered in `BindingKinds`; served by the cache service behind H44's gateway |

## 2. User scenarios

1. **A deploy needs no purge (P1).** `web` answers `/pricing` with `s-maxage=300`. Release 8 goes live:
   the first request is a `MISS` rendered by release 8, never release 7's HTML. A rollback to 7 is a `HIT` on 7's
   entries. *Test:* `edge-sandbox`; control: a route with a stable cache id keeps its entry across the deploy.
2. **Assets survive a stopped origin (P1).** `site` has 2,000 static files and 300 prerendered pages; its
   process is stopped. Every file and page still answers, and nothing wakes (H38). *Test:* zero upstream connections.
3. **Revalidate one page by tag (P1).** App code calls `env.CACHE.revalidateTag("post:42")`; on every
   linked edge node the next request for `/blog/42` gets the regenerated page within 1 s; other pages stay `HIT`.
4. **A thousand first visitors (P1).** 1,000 simultaneous requests for an uncached page cause one origin request.
5. **A second upload sends nothing (P1).** Re-deploying an unchanged site uploads 0 files; changing one file uploads 1.
6. **An open tab survives a deploy (P1).** A browser on release 7 asks for `/assets/app.3f9c.js` and calls a function
   after release 8 is live: both are served by release 7 for the window; after it the answer carries the skew header.
7. **A resized image (P2).** `/_ever/image?url=/hero.jpg&w=640` returns AVIF to a browser that accepts it and JPEG to
   one that does not; a `url` outside the allow-list is refused; the second request is a `HIT`.
8. **A cluster (P2).** The same resource on an attached cluster behaves the same through the cache Deployment.

## 3. Decisions

### 3.1 Ownership and where it runs

1. **Three plugins, none depending on another:** `cache` (ids `cpg_` purge, `cph_` purge hook), `assets` (`aset_`
   asset set, `aup_` upload session), `imaging`. No `token_prefixes`. They meet in `crates/contracts/edge`,
   `crates/contracts/assets` and H44's `BindingKinds`. Turning one off removes its feature only: without `cache`
   nothing is cached (`Cache-Status: …; fwd=bypass`); without `assets` a static output is served by H11's
   `ever-one static` process (decision 22); without `imaging` the endpoint answers `404`.
2. **The cache service is its own process:** `ever-one cache`, one per edge node (H26 decision 28) and on any node
   that hosts a workload holding a `cache` or `assets` binding, supervised by the agent like H38's activator and
   surviving agent updates (listening sockets are handed over). It is provider-neutral: a route that uses any H39
   feature gets upstream `Upstream::Cache`; the service calls back the provider's **origin listener** (a second
   listener of the provider on a unix socket that holds H06's upstreams, H38's balancing and activator and H43's
   function header unchanged). A proxy's own cache module was not chosen: release keys, the tag sequence, manifest
   lookups and pins must behave the same under `edge-caddy`, a later `edge-native` and on clusters (Q-H39-1).
   While the service is down: cached routes go straight to the origin listener (`fwd=bypass`), assets and images
   answer `503`, `Retry-After: 1`; the agent restarts it within 1 s and the disk store is kept.
3. **Order on a request:** TLS → H06's own answers (redirects, sign-in gates, IP allow-lists, rate limits,
   maintenance; H41's rules when they exist) → the cache service: (a) choose the release (decision 30) → (b) forced
   redirect rules → (c) asset lookup → (d) image endpoint → (e) remaining redirect rules → (f) the release's
   dispatch table, when H42 compiled one, picks the origin → (g) cache lookup → (h) the origin listener. Gates run
   first, so a cached response is never sent to a request a gate would refuse. Routes
   with `assets` or `skew` send every request through the service (bodies are streamed, upgrades are spliced);
   routes with only `cache` send `GET` and `HEAD`.

### 3.2 What is cached

4. **Caching is opt-in per route** (`Route.cache`, part of the release). Absent = nothing is cached and responses pass
   through byte for byte. H42 sets it for kinds `site` and `zero-site` from the build output; `app`, `stack`, `service`
   and `function` resources switch it on with `cache: {}`. With it on, a response is stored only when it is a `GET` (a
   `HEAD` is answered from the stored `GET`), has a status RFC 9111 lists as cacheable by default, and carries
   **explicit freshness** in the winning header of decision 6. No heuristic freshness, no caching by content type.
5. **Never stored, whatever the headers say:** a request with `Authorization` (unless the route sets
   `allow_authorized` and the response says `public`); a request carrying a cookie named in `bypass_cookies[]`; a
   route behind an H06 gate (`auth` ≠ `none`) unless `behind_auth: true`; a response with `Set-Cookie`,
   `Cache-Control: private` or `no-store`, `Vary: *`, or a `Vary` on `Cookie` or `Authorization`; upgrades,
   `text/event-stream`, gRPC; a body above `max_object_mib` (512; route maximum 5,120), which streams through. A
   request cookie alone does not disable caching and is never part of the key. **Ranges:** a single range is answered
   from a complete stored entry (`206`, `If-Range` honoured); a range request that misses is forwarded as it is and
   not stored; several ranges get the full body.
6. **Three headers, first present wins for the edge:** `Ever-CDN-Cache-Control` (always removed from the response) >
   `CDN-Cache-Control` (RFC 9213; passed on unless `strip_cdn_header`, because another cache may sit in front, H06
   decision 11) > `Cache-Control` (always passed on unchanged). Honoured: `s-maxage` (over `max-age`), `max-age`,
   `no-store`, `private`, `no-cache` (store, revalidate before every use), `must-revalidate` (never serve stale),
   `stale-while-revalidate`, `stale-if-error`, `immutable`. TTL is clamped to 1 s – `ttl_max` (default and ceiling
   31,536,000 s). `Age` is set. A client's `Cache-Control: no-cache` is ignored unless `honour_client_no_cache`.
7. **Stale responses.** Inside `stale-while-revalidate` the stale entry is sent at once and one background
   revalidation runs per key per node. Inside `stale-if-error` a stale entry is sent when the origin answers `500`,
   `502`, `503`, `504`, cannot be reached, times out or is asleep and the request may not wake it. Route defaults
   `swr_default` and `sie_default` (0) apply when the response names none. Revalidation is conditional when the entry
   has an `ETag` or `Last-Modified`; a client's own conditional request is answered `304` from the store.
8. **The key** = scope (environment, resource, route) + **release id** (decision 9) + host + path + query + variant.
   Query: `all` (default; sorted), `none`, `include[]` or `exclude[]`; `ignore_tracking: true` drops a constant list
   of campaign parameters. Variant = the request headers the response's `Vary` names (at most 8; `Accept-Encoding` is
   reduced to `br`, `zstd`, `gzip`, `identity`) plus **custom key parts** from the route's `key[]` or the response
   header `Ever-Vary`: `header=<name>`, `cookie=<name>`, `query=<names>`, `language=<list>` (first match of
   `Accept-Language`), `device` (`mobile`, `tablet`, `desktop`), `accept=<media types>`. At most 8 parts and 64
   variants per base key; the least recently used variant is dropped. Text bodies of 1 KiB or more that arrive
   unencoded are compressed once per encoding at first use.
9. **The release id is in every key, so a deploy needs no purge** and can never serve another release's response;
   a rollback finds its entries where it left them. **Opt-out:** `Ever-Cache-Id: <id>` on a response, or
   `stable_id` on the route, replaces the release id: such entries survive deploys and end only by TTL or purge.
   Preview refs (H12) are separate resources, so separate scopes.
10. **Request collapsing.** One origin fetch per key per node; waiters (at most 1,000 per key) receive the same
    bytes as they arrive. If the response turns out not to be storable, waiters are released to fetch on their own
    and the key is marked pass-through for 30 s so later requests do not queue behind it.
11. **Status headers** on every response the service touches: `Cache-Status` (RFC 9211) with members `ever-edge`,
    `ever-upper` and `ever-durable` (`hit`, `fwd=miss|stale|bypass`, `stored`, `ttl`, `detail`), and the one-word
    `X-Ever-Cache`: `HIT`, `MISS`, `STALE`, `REVALIDATED`, `BYPASS`, `PRERENDER`, `ASSET`.

### 3.3 Tags and purge

12. **Tags.** A response declares them with `Cache-Tag` and `Ever-Cache-Tag` (comma-separated, merged; both removed
    from the response unless `expose_tags`); prerender entries and `cache.set` carry them as data. 1–256 bytes each,
    case-sensitive, no comma or control character, at most 128 per response (more: not stored, `detail=tag-limit`).
    A tag's namespace is the **environment** (and the ref for previews), so one tag covers every resource in it.
13. **The tag index is a sequence, not a scan.** Every purge gets a sequence number from One. A node stamps each
    entry with the highest sequence it had applied when the origin fetch began; an entry is usable only while no
    purge matching it has a higher sequence. Purge by tag or of everything is one row; purge by URL or prefix is a
    range over the node's ordered entry index, remembered for 10 minutes to catch fetches in flight. No clock is
    compared across machines. `p_cache.tags` keeps the latest sequence per tag (a 16-byte hash, never the text) and
    is the durable index every node mirrors.
14. **Purge** `cache.purge { environment | resource, release?, tags[] | prefixes[] | urls[] | everything, mode }`:
    at most 100 selectors per call, 60 calls per minute per environment (`429` beyond; quota `cache.purges_per_minute`).
    `mode: invalidate` (default) marks entries stale: they may be served for `invalidate_grace_seconds` (30; 0–600)
    while one regeneration runs. `mode: delete` makes the next request wait for the origin. **From app code:** binding
    kind `cache` — `purge(…)`, `revalidateTag(tag)`, `revalidatePath(path)` — through H44's gateway, so the app holds
    no token. **From outside:** the action, or a **purge hook** `POST /v1/cache/hooks/{id}/{secret}` with
    `{ tags, paths }` for content systems (the secret is stored as a hash, shown once).
15. **Fan-out and consistency.** The purge row and its outbox event commit together; program `cache.purge` sends
    agent command `cache.purge { seq, scope, selector, mode }` over H04's link to every node serving the scope and
    collects acknowledgements. **Bound:** applied on every linked node within 1 s at p99 (target 300 ms) in a pool of
    50 nodes; `wait_ms` (≤ 10,000) makes the action answer with applied and pending nodes. A purge from app code is
    applied on its own node before the call returns, then travels up the link. A node reports `applied_seq` in its
    state; on reconnect One replays what it missed in order (purges are kept 30 days; a node further behind drops the
    affected scopes). **While a node is unlinked a purge issued elsewhere is not applied there:** it keeps serving
    (`unlinked_policy: serve`, default) or, with `revalidate`, revalidates every non-asset entry with the origin after
    60 s. The console shows such a node as `behind` with its sequence.
16. **Optional upper tier.** A pool setting `cache.upper_tier: off | auto | <node>` (H26) names one edge node whose
    cache service the others ask over the mesh (port 7420, mesh peers only) before the origin, so a pool regenerates
    a key once. `auto` picks the edge node with the most free cache disk and re-elects on loss; an unreachable upper
    tier is skipped after 100 ms. One per pool here; one per region when H56 groups pools.
17. **Storage.** Memory (index and bodies up to 64 KiB; `min(256 MiB, 5 % of RAM)`) and disk (`/var/lib/ever-one/cache`;
    `min(20 GiB, 10 % of the filesystem)`, never below 15 % free), both settable per node or pool. Bodies are files
    named by SHA-256; the index is `redb` (MIT or Apache-2.0). Eviction is least recently used from 90 % down to
    80 %; an entry unread for 31 days is dropped; on shared capacity one workspace may hold at most half the budget
    while others are being evicted. A restart keeps the store; a corrupt index is rebuilt from the files.

### 3.4 Incremental regeneration

18. **Prerender entries.** `Workload.prerenders` (compiled by H42 from the build output) names an index of entries
    `{ path, body, status, headers, revalidate_seconds | never, tags[], group, allow_query[], key[] }` whose bodies
    are in the resource's system blob store `_render` (`scope: release`, H44 decision 20; filled by the build's
    artefact step). The edge serves an entry without contacting the origin (`PRERENDER`). When it is stale (age above
    `revalidate_seconds`, or a tag purged) the stale body is served and one **regeneration** runs: `GET` of the path
    to the route's origin with `Ever-Revalidate: 1` and the release's revalidate token (both stripped from client
    requests), at most 4 at a time per resource. The result replaces the entry in the node store and, by conditional
    write, in `_render`; entries with the same `group` are replaced together. A failing regeneration keeps the stale
    entry, backs off from 5 s to 5 min and raises `cache.regeneration_failing` after five failures.
19. **The three slots a framework needs, and where each lives:**

    | Slot | API on the `cache` binding | Lives in | Why there |
    |---|---|---|---|
    | Incremental cache store | `get(key)`, `set(key, value, { ttl, tags, durable })`, `delete(key)`; value ≤ 5 MiB (64) | `durable: true`: `_render`, the release's generation, read through the node store; otherwise the node store only | durable, shared by replicas and nodes, per release |
    | Tag index | `tagState(tags[])`, `revalidateTag(tag)` | One's purge sequence (`p_cache.tags`), mirrored on every node | one lookup in memory; one mechanism for pages, data and HTTP entries |
    | Revalidation queue | `revalidate({ path, headers? })` | the cache service of the node: in memory, de-duplicated by key, at most 10,000 | staleness is the durable state: a lost job is re-created by the next request |

    H44's `kv` and `queue` are not used: a cached or static site must not need a database on its capacity (Q-H39-4).
20. **Per release, and after a rollback.** Durable entries of release R−1 stay while R−1 is in H01's keep set, so a
    rollback serves them at once; node entries of R−1 are still there unless evicted; tags are per environment, not
    per release, so a purge made since applies to R−1's entries too (no stale page returns); stable-id entries are
    shared. A promote (H10) fills the new release's generation from the build-time objects of the source release;
    run-time entries are not copied.
21. **Partial prerendering is a later phase with this contract:** a prerender entry may carry `resume { path, method,
    headers, state }`. The edge sends the cached shell at once, calls the origin with the resume request and the
    stored state as its body, and appends that stream to the same response; a failure after the shell ends the
    stream. Capability key `cache.resume`; until a target reports it, such an entry is served by the origin.

### 3.5 The versioned static-asset store

22. **An asset set per release.** `Workload.assets { set, manifest_digest, serve }` names an immutable set, so the
    workload hash covers the files. Blobs are stored by SHA-256, de-duplicated per **project** (never across
    projects). Engine `objects`: a bucket per project from H34's `ObjectService`. Engine `fs`: a directory of One's
    `storage` contract, for installs without an object service; nodes fetch from One by a signed URL. `engine: auto`
    prefers `objects`. **Fallback:** on a target without the `assets` capability the kind's compile adds H11's
    `ever-one static` process fed from the same set, so the release is valid everywhere and only speed differs.
23. **Upload: manifest first, then only what is missing.** (1) `POST /v1/assets/uploads { resource, files: { path →
    { sha256, size, type? } } }` → `{ upload, missing[], put }`; (2) the client sends each missing blob (`PUT`, hash
    verified while streaming; files under 64 KiB may go in batches of at most 500 files and 32 MiB); (3)
    `…/{upload}/complete` checks every hash, writes the manifest and answers `{ set, manifest_digest }`. A manifest
    that already exists returns its set. Callers: H11's artefact step under the build's grant, and `ever-one assets
    upload` with a deploy token (`assets:upload`). Limits by plan: 20,000 / 100,000 / 500,000 files per set; a file
    ≤ 25 MiB / 100 MiB / 1 GiB; a session lives 60 minutes.
24. **Assets never reach a workload.** A node holds the manifest of every release it may serve and a local,
    content-addressed copy of the blobs: at rollout it fetches up to `prefetch_mib` (1,024) per release, documents
    first, and the release goes live after that; the rest is fetched on first request and kept. A request is answered
    by manifest lookup before any routing to compute: no upstream connection, no wake. Responses carry `ETag`,
    `Content-Type` (from the manifest), `Accept-Ranges`; files flagged immutable get `public, max-age=31536000,
    immutable`, all others `public, max-age=0, must-revalidate` (the edge answers the `304` itself).
25. **Serving modes** (`serve`, from H42 or the resource spec): `html: auto` (`/a` → `/a.html` or `/a/index.html`);
    `trailing_slash: auto | always | never | ignore` (`auto` redirects `308` to the form the file has); `not_found:
    none` (fall through to compute, else a platform `404`), `page` (the nearest `404.html`, status 404) or `spa`
    (`/index.html` with 200 for a path whose last segment has no dot); `compute_first[]` patterns (`!` negates)
    send a path to compute although a file exists. Methods other than `GET` and `HEAD` always go to compute.
26. **Headers and redirects files** at the root of the static directory, compiled into the manifest at `complete`:
    `_redirects` — `from to [status]` per line; `*` at the end and `:name` segments; status 301 (default), 302, 303,
    307, 308, 200 (rewrite to another file), 404, 410; `!` after the status forces the rule over an existing file;
    at most 2,000 rules without and 100 with placeholders. `_headers` — a path pattern line, then indented
    `Name: value` lines (`! Name` removes); at most 100 blocks; hop-by-hop headers, `Content-Length`,
    `Content-Encoding` and `Set-Cookie` are refused. H11's `ever-redirects.txt` is read as `_redirects`. A syntax
    error fails `complete` with its line; an unsupported option skips the rule and is reported on the set.
    **Precedence:** H06's rules (HTTPS, apex, route `redirects[]`, gates) → forced `_redirects` → a file → other
    `_redirects` → not-found mode or compute. `_headers` apply to asset responses; H06's route `headers` apply last.
27. **Retention.** A set lives while its release is in H01's keep set or inside the skew window. `assets.gc` (daily,
    per project) deletes blobs no set has referenced for 7 days. A node keeps the blobs of the current release, the
    previous one and every release in the window; others are fetched again when a rollback needs them. An immutable
    file missing from the chosen release is looked up in the retained releases, newest first, so a hashed file never
    answers `404` right after a deploy.

### 3.6 Skew protection

28. **A pin names a release id or a build id** (`EVER_ONE_BUILD`, known at build time; it means the newest retained
    release of that build). Sources, in order: header `X-Ever-Release`, query parameter `ever-release`, cookie
    `__ever_release`; `skew.sources[]` may add names a framework already sends. With `skew.cookie` (default on) the
    edge sets the cookie (`Secure; HttpOnly; SameSite=Lax; Max-Age=<window>`) on every document navigation to the
    release that served it.
29. **What is pinned:** asset requests, image requests and requests matching `skew.patterns[]` (default: every
    request that is not a document navigation). A navigation without an explicit header or query pin always gets the
    current release, so a reload moves the client forward.
30. **Choosing the release:** a valid pin, else the release H40 chose for the request (internal header
    `X-Ever-Route-Release`; H40 owns splits and its signed override, which beats a pin), else the current pointer
    (H10). **Window:** `skew.window_seconds` 43,200 (60 – 604,800), counted from when a release stops being current.
    Inside it the release's assets, prerender entries and function units are retained (H43 keeps units of retained
    releases loaded without triggers); processes are not kept (`skew.compute: assets-only`, default; `retain` is a
    later option on H38's sleep). **When the pinned release cannot serve** (outside the window, pruned, compute not
    retained) the current release answers and adds `X-Ever-Skew: stale; current=<id>`; a missing asset is `404` with
    the same header. Clients reload on it.

### 3.7 The image endpoint

31. **`GET /_ever/image`** on any host of a resource whose release has `Workload.images`, answered by the cache
    service. Parameters: `url` (a root-relative path — an asset of the chosen release, else the route's origin — or
    an absolute `https` URL), `w` and `h` (1–8,192), `dpr` (1–3), `fit` (`contain` default, `cover`, `fill`,
    `scale-down`; never upscales unless `fill`), `pos`, `q` (1–100, default 75), `fm` (`auto` default, `avif`, `webp`,
    `jpeg`, `png`). `widths[]` and `qualities[]`, when set, are allow-lists; without `widths[]`, `w` is rounded up to
    a fixed ladder of 16 steps. `fm=auto` chooses from `Accept`: AVIF, then WebP, then the source format; the
    response says `Vary: Accept`. `aliases[]` map a framework's own image path and parameter names onto the
    endpoint. Unknown parameters are `400`.
32. **Sources.** Remote URLs must match `remote[]` (`https` only; exact host or `*.` wildcard; optional port and
    path prefix; at most 50) and are fetched through `crates/outbound`: public addresses only, checked again on each
    of at most 3 redirects, no cookie or credential forwarded, 10 s. Animated images and, with `allow_svg`, SVG are
    passed through untouched (SVG with `Content-Security-Policy: script-src 'none'; sandbox`).
33. **Limits and abuse controls:** source ≤ 25 MiB and ≤ 50 megapixels (checked before allocation); output ≤ 10 MiB;
    10 s of CPU per transform; `min(cpus, 4)` workers and 64 queued per node, then `503`; 20 new transforms per
    second per resource (burst 100), then `429`; failures cached 60 s; `images.signed` requires `s=<HMAC-SHA256>` of
    the parameters under a generated variable (H09) for sites that build URLs on the server.
34. **Caching.** The result is stored in the node cache keyed by the source's content hash (known from the manifest
    for assets), the parameters and the output format, so an unchanged image is not transformed again after a deploy;
    other sources key on release and URL. TTL = `max(minimum_ttl (3,600), the source's)`; immutable sources give
    immutable results. Every result is tagged with its source, so `cache.purge` reaches it.
35. **Codecs: permissive only, each checked.** Decoding and encoding run in `ever-one image-worker`: a separate
    process with no network, a syscall filter and a 512 MiB limit, never in the agent or the cache service.

    | Format | Decode | Encode |
    |---|---|---|
    | JPEG | `zune-jpeg` (MIT / Apache-2.0 / Zlib) | `jpeg-encoder` (MIT / Apache-2.0) |
    | PNG, GIF | `png`, `gif` (MIT / Apache-2.0) | `png` |
    | WebP | `image-webp` (MIT / Apache-2.0) | `libwebp` (BSD-3-Clause) through `libwebp-sys` |
    | AVIF | `libavif` + `dav1d` (both BSD-2-Clause) | `ravif` (BSD-3-Clause) on `rav1e` (BSD-2-Clause) |
    | resize, orientation | `fast_image_resize` (MIT / Apache-2.0), `kamadak-exif` (BSD-2-Clause) | — |

    Excluded by licence: every `libvips` binding (LGPL), `libheif` (LGPL; no HEIC), and the MPL-2.0 container
    parsers `mp4parse` and `avif-parse` (so AVIF input does not go through the `image` crate's AVIF feature). SVG is
    never rasterised. `cargo deny` gates the list; a codec that fails it is removed and its format passed through.

### 3.8 Targets, observability, meters

36. **Capabilities** (additive to H03 decision 7a): `cache { tags, upper_tier, resume }`, `assets`, `images
    { formats[] }`, `skew`. `node` and `node-pool` report all; `kubernetes` reports them in `agent` and `in-cluster`
    modes; `zero-runtime`, `gitops` and `token`-mode clusters report none. **Nothing is refused:** `Route.cache`,
    `images` and `skew` on a target without the key are inactive (condition `CacheInactive`, `ImagesInactive`,
    `SkewInactive`) and assets use decision 22's fallback.
37. **A single node** runs one cache service: the node store and `_render` on engine `fs` are the same disk, and
    the interface still tells the durable tier from the evictable one. **Kubernetes:** Deployment `ever-one-cache`
    in `ever-one-system` (two replicas when a cached resource has more than one; an `emptyDir` or a volume of class
    `cache.storage_class`); a cached route's backend is its Service, which forwards to the workload's Service or to
    H38's cluster activator; purges reach each pod through the in-cluster agent.
38. **Observability (to H16):** access lines gain `cache` (the `X-Ever-Cache` word) and `release`; series
    `edge_cache_requests_total{status}`, `edge_cache_bytes_total{status}`, `edge_cache_store_bytes`,
    `edge_cache_evictions_total`, `edge_cache_collapsed_total`, `edge_cache_purge_lag_ms`, `edge_regenerations_total
    {result}`, `assets_requests_total`, `image_transforms_total{result}`, `image_transform_ms`.
39. **Meters (to H24).** No new priced meter by request or byte. `CacheRequests` (detail `hit`, `miss`, `stale`,
    `asset`, `prerender`) and `ImageTransforms` are counted and zero-rated. `ImageTransformCpuMs` is machine time,
    priced at cost on Ever-managed shared capacity only (H43's rate). Assets on Ever-managed object storage are
    `ObjectGibHours` (H34); cache disk is node time; responses served are `EgressBytes` as before. Quota keys:
    `assets.files_per_set`, `assets.file_mib`, `cache.purges_per_minute`, `imaging.transforms_per_day`.

### 3.9 Surfaces (constitution IX)

40. **Actions:** `cache.status|explain|purge|analytics`, `cache.purges.list|get`, `cache.prerenders.list`,
    `cache.hooks.create|list|delete`, `cache.settings.get|set`; `assets.uploads.create|batch|complete`,
    `assets.sets.list|get|diff`, `assets.files.list|get`, `assets.gc`; `imaging.settings.get`, `imaging.test`,
    `imaging.usage`. `cache.explain { url }` returns, per node, the key parts, variants, tags, age and why the answer
    would be a hit or a miss. **REST** under `/v1/cache/…`, `/v1/assets/…`, `/v1/imaging/…`. **CLI:** `ever-one cache
    status|explain|purge|purges|analytics|hooks`, `ever-one assets sets|ls|get|diff|upload|gc`, `ever-one images
    test|usage`. **MCP** tools for each (`destructiveHint` on `mode: delete`, `everything` and `assets.gc`).
    **Permissions:** `cache:read`, `cache:purge`, `cache:manage`; `assets:read`, `assets:upload`, `assets:manage`;
    `imaging:read`, `imaging:manage`. **Topics:** `cache:<workspace>` (`cache.purged`: `id, environment_id,
    resource_id, mode, kind, nodes_applied, nodes_total`; `cache.node`: `node_id, applied_seq, state`),
    `assets:<workspace>` (`assets.set_created`: `id, resource_id, files, bytes, uploaded`). **H17 events:**
    `cache.purge_lagging`, `cache.regeneration_failing`, `assets.limit_reached`, `imaging.rate_limited`.
41. **Console.** `packages/plugins/cache`: a **Cache** tab on resource pages (hit ratio, requests by status, bytes
    served from cache, slowest and most-missed paths, prerender entries with age and tags; the purge form — tag,
    prefix, URL or everything, with mode — and its history with per-node progress; "Explain a URL").
    `packages/plugins/assets`: an **Assets** tab per release (file tree with size, type, hash and the immutable flag,
    header and redirect rules, findings, diff against another release, download). `packages/plugins/imaging`: an
    Images card (effective policy, a test form, usage).

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/edge` | T1 | `HttpRoute.cache|assets|skew|images`, `Upstream::Cache`, `EdgeState.cache`, capability keys, constants (header names, tracking parameters, width ladder), conformance scenarios E1–E17 |
| `crates/contracts/assets` | T1 | new: `AssetEngine`, `AssetManifest`, `ServeOptions`, rule types, the upload protocol types, conformance kit |
| `crates/contracts/deploy` | T1 | `Workload.assets|prerenders|images|skew`, `Route.cache`; capability keys |
| `crates/contracts/node-proto` | T1 | commands `cache.purge`, `cache.reset`, `cache.explain`; state `cache { applied_seq, store }`; events `cache.purge_request`, `cache.stats`, `cache.regeneration` |
| `crates/contracts/billing`, `metrics`, `logs` | T1 | meters `CacheRequests`, `ImageTransforms`, `ImageTransformCpuMs`; the series of decision 38; access fields |
| `crates/edge-cache` | T2 | new: policy, key, store, tag sequence, collapsing, regeneration, manifests, rules, pins, upper tier, the binding endpoint |
| `crates/image-transform` | T2 | new: parameter model, negotiation, the worker protocol, codecs |
| `crates/plugins/cache`, `assets`, `imaging` | T4 | new: schemas, programs, actions, routes, topics, binding kinds |
| `crates/plugins/edge-caddy`, `edge-fake` | T4 | the origin listener, `Upstream::Cache`; the fake's in-memory cache |
| `crates/plugins/target-node`, `kubernetes`; `crates/k8s-render` | T4 / T2 | edge state with cache data; `ever-one-cache` Deployment and Service |
| `crates/runner-agent`, `crates/server` | T2 / T5 | supervision of `ever-one cache` and `ever-one image-worker`; CLI; `loadtest cache` |
| `packages/plugins/cache`, `assets`, `imaging` | — | the console pieces of decision 41 |

## 5. Surfaces

See decisions 40 and 41. Lists are keyset-paginated; analytics read H16's store and say "as of {time}" when the
stream is down; every page shows the equivalent CLI command.

## 6. Acceptance criteria

- **A-H39-1** Additive: workloads without the new fields keep their golden hashes; a route without `cache`, `assets`,
  `skew` or `images` produces the same provider configuration as before (golden); every existing suite passes.
- **A-H39-2** `edge` conformance E1–E17 passes on `edge-fake` and on `edge-caddy` with the cache service.
- **A-H39-3** Each rule of decisions 4 and 5 has a stored case and a not-stored control; a response with `Set-Cookie`
  or to a request with `Authorization` is never served to a second client (10,000 generated request pairs).
- **A-H39-4** Header precedence, `s-maxage`, `no-cache`, `must-revalidate`, both stale directives and the TTL clamps
  behave as decisions 6 and 7 say (fake clock); `Ever-CDN-Cache-Control` never reaches a client.
- **A-H39-5** Scenario 1: a new release never serves an older release's entry; a rollback hits the old entries; a
  stable id keeps its entry. Key parts and `Vary` split entries as decision 8 says; the 65th variant evicts one.
- **A-H39-6** Scenario 4: 1,000 concurrent misses make one origin request; an unstorable response releases the
  waiters and later requests do not queue.
- **A-H39-7** Purge by tag, prefix, URL and everything, in both modes; a response fetched before a purge and stored
  after it is not served as fresh; purge by tag over 1,000,000 entries completes in under 50 ms on a node.
- **A-H39-8** Fan-out: p99 ≤ 1 s to 50 linked sandbox nodes; a node unlinked during ten purges applies all ten in
  order on reconnect; a node 31 days behind drops the scopes; a purge from app code is visible on its own node when
  the call returns; no purge is applied twice.
- **A-H39-9** Scenario 3 on a three-node pool, with and without the upper tier (with it: one regeneration).
- **A-H39-10** Prerender entries are served with the origin stopped; time-based and tag-based staleness serve stale
  and regenerate once; a group is replaced together; a failing regeneration keeps the stale entry and backs off.
- **A-H39-11** The `cache` binding passes one suite from a function and from a container; durable entries are read
  by a second node; after a rollback the old release's entries are served and a tag purged in between is honoured.
- **A-H39-12** Scenario 5; a blob with a wrong hash is refused; two racing uploads of one manifest give one set; a
  blob of another project is never reported as present.
- **A-H39-13** Scenario 2 with zero upstream connections and no wake; `304`, single ranges and the two cache-control
  classes are correct; a release does not go live before its prefetch ends.
- **A-H39-14** Every serving mode of decision 25 and every rule form of decision 26, with the precedence order
  (one fixture per step); limits and syntax errors are reported with the line.
- **A-H39-15** Retention: `assets.gc` never deletes a blob of a kept or in-window release (property test over
  release histories; an unreferenced 8-day-old blob is the control); a hashed file of the previous release answers
  after a deploy.
- **A-H39-16** Scenario 6: pinned assets and function calls reach the old release inside the window; a navigation
  moves forward; outside the window the skew header is present; H40's chosen release is used when there is no pin.
- **A-H39-17** Image endpoint: negotiation by `Accept`, every `fit`, allow-lists, the ladder, the signed mode; a
  remote URL resolving to a private address and a redirect out of the allow-list are refused (a public host is the
  control); a 60-megapixel source and a decompression bomb are refused without exceeding the worker's memory limit.
- **A-H39-18** `cargo deny` passes with the codec list; the worker has no network and is killed at its limits; a
  worker crash fails one request only.
- **A-H39-19** A target without the capabilities serves the same release through the fallback process, uncached,
  with the three conditions set; the cluster sandbox passes scenarios 1–3.
- **A-H39-20** `ever-one loadtest cache`: ≤ 1 ms p99 added on a hit and on an asset at 5,000 requests/s per node;
  ≤ 2 ms p99 added on a miss; a restart serves from the kept store within 2 s.
- **A-H39-21** Meters: counts equal the access lines; nothing but `ImageTransformCpuMs` on Ever-managed shared
  capacity is priced; replaying usage changes nothing.
- **A-H39-22** Every action answers on REST, CLI and MCP; topics carry only allow-listed fields; no body, tag text
  or URL is written to One's database outside `p_cache.purges` (planted values; a purge row is the control).

## 8. Not in this spec

Percentage splits, the private URL per release, middleware before routing, connection holding (H40); edge rules,
bot policy, attack mode, deployment protection (H41); the build output and the adapters that fill these objects, the
kind `site`, compatibility dates (H42); functions (H43); the blob store, the gateway and the SDK (H44); regions and
one upper tier per region (H56); web analytics (H54); a rule table with conditions and transforms beyond H06's
routes and decision 26's files; proxying to origins outside One; video and audio transformation; retaining
processes for skew (`skew.compute: retain`); a content-delivery network outside the installation's own nodes.

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H39-1 | The cache: a module of the proxy, or One's own process | Its own process beside the proxy, provider-neutral; an `edge-native` provider may absorb it. |
| Q-H39-2 | Caching by default | Off for `app`, `stack`, `service`, `function`; on for build outputs (H42). Only explicit freshness is honoured. |
| Q-H39-3 | Purge consistency | Eventual: ≤ 1 s on linked nodes, in order; an unlinked node serves until it reconnects (`revalidate` is the opt-in). |
| Q-H39-4 | Where the tag index and the revalidation queue live | Not in H44's `kv` and `queue`: One's purge sequence mirrored on nodes, and an in-memory queue; no database on the tenant's capacity. |
| Q-H39-5 | Tag namespace | The environment (per ref for previews), not the resource. |
| Q-H39-6 | Default invalidation verb | `invalidate` with 30 s of grace; `delete` is explicit. |
| Q-H39-7 | Where assets live without an object service | In One's `storage` directory; nodes keep local copies. |
| Q-H39-8 | De-duplication scope of blobs | The project: no presence oracle across projects or workspaces. |
| Q-H39-9 | Default skew window, and what is retained | 12 h, at most 7 days; assets, prerender entries and functions, never processes. |
| Q-H39-10 | Signature on the pin | None: the pin can only reach a release that was current inside the window. H40's override is signed. |
| Q-H39-11 | AVIF input, HEIC, SVG rasterising | AVIF through `libavif` and `dav1d` in the worker; no HEIC; SVG never rasterised. |
| Q-H39-12 | A price for requests or transformations | None; transformation CPU time at cost on Ever-managed shared capacity. |
| Q-H39-13 | Tag text in One's database | Only in the purge row a person or app made (30 days); the index keeps hashes. |

## 10. Constitution check

I (three plugins; `edge` and `assets` are contracts with a fake and real providers; no sibling edge) ✓ · II (`redb`,
`hyper`, the codec table: MIT, Apache-2.0 or BSD; LGPL and MPL parts named and excluded; `cargo deny`) ✓ · III (no
response, asset or image in One's database; assets on the project's own storage; time-only billing) ✓ · IV (purges
and asset sets through the outbox; pages work with the stream down) ✓ · V (A-H39-7, A-H39-8, A-H39-20) ✓ · VI ✓ · VII
(a control for every refusal) ✓ · VIII (one node, no object service and no database on the tenant's side needed) ✓ ·
IX (decision 40) ✓ · X (H11's `static` server stays as the fallback) ✓ · XII (`X-Ever-Cache`, `behind`, the three
conditions) ✓ · XIII (D-H0; `hosting` unchanged) ✓.

## 11. Additions to other specs

| Spec | What is added (additive, default = unchanged behaviour) |
|---|---|
| H01 | workload fields `assets`, `prerenders`, `images`, `skew`, `Route.cache`; `Releases::keep_set` also returns asset sets and the releases inside a skew window |
| H03 | capability keys `cache`, `assets`, `images`, `skew`; the rollout's readiness waits for `assets_ready` |
| H04, H05 | `node-proto` additions of §4; the agent supervises `ever-one cache` and the image worker; asset blobs of retained releases join the keep set |
| H06 | route fields and `Upstream::Cache`; the origin listener; access-line fields `cache` and `release`; "CDN/caching (later)" in its §7 is this spec |
| H07 | Deployment and Service `ever-one-cache`, the backend switch for cached routes, a NetworkPolicy rule |
| H10 | the pointer change is what switches the edge's current release; promote fills the new generation from build-time objects; rollback targets inside the window keep their units |
| H11 | the artefact step uploads `static` output as an asset set (`serve: edge`, default where the target has `assets`); `ever-one static` can read an asset set |
| H12, H21 | a cache scope per ref; `zero-site` carries the new workload fields; `renderer-zero` calls `cache.purge` before the runtime's revalidate receiver |
| H16, H17, H24, H25 | the series and access fields of decision 38; four events; three meters and four quota keys; the Cache and Assets tabs |
| H26, H30 | pool setting `cache.upper_tier`; mesh port 7420 between edge nodes; the image worker's sandbox profile |
| H34 | a bucket per project through `ObjectService`; presigned `GET` for nodes; a SHA-256 checksum checked on `PUT` |
| H38 | a regeneration request wakes a sleeping origin like any request; assets, prerender hits and image hits never do |
| H40 | internal header `X-Ever-Route-Release` from the split to the cache service; a pin wins over a split, the signed override over both |
| H43 | units of retained releases stay loaded, routed only by pin, without triggers; function routes pass through the origin listener |
| H44 | binding kinds `cache` and `assets`; system store `_render`; the gateway forwards both kinds to the cache service's socket |
