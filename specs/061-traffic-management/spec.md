# Spec H40: Traffic management — two releases can serve at once, and every request reaches the right one

**Parents:** [H06](../027-edge-domains-tls/spec.md) (the `edge` contract), [H10](../031-releases-deployments/spec.md)
(pipeline, pointer, rollout policy), [H01](../022-resource-model/spec.md) (immutable releases, keep set),
[H38](../059-autoscaling-scale-to-zero/spec.md) (activator, holds), [H39](../060-edge-cache-static-assets/spec.md)
(pins), [H43](../064-functions/spec.md) (the invocation protocol), [H26](../047-node-pools/spec.md),
[H16](../037-observability/spec.md), [H23](../044-access-control/spec.md); the H40 row of the [README](../hosting/README.md).

---

## 1. What this adds

H10 replaces the instances of a release safely. H40 lets **two releases run side by side** and decides, per request,
which one answers: by weight with sticky keys, by header, by a signed override or by its own private URL. The same
component runs code before routing, replays a request where the app asks, holds requests and connections, and fails
over between pools.

| Piece | Where |
|---|---|
| **The `traffic` plugin**: tracks, assignments, ramps, release URLs, overrides, pool sets, holds, edge generations and upgrades | new plugin `crates/plugins/traffic`, schema `p_traffic` |
| **The director**: a provider-neutral process in the request path with ordered stages (H41 adds its own) | `ever-one director`, supervised by the node agent; module `edge::director` in `crates/contracts/edge` |
| **Tracks**: a second release of one resource kept running beside the current one | `WorkloadTarget::stage_track`, `retire_track`; capability key `traffic` (additive) |
| **Traffic policy** in the resource spec: `deploy.traffic` (mode, ramp plan, sticky keys, match rules) | `crates/contracts/resources` (`deploy.schema.json`, additive) |
| **Workload additions**: `Workload.middleware`, `Route.replay`, `Route.realtime`; placement `also[]` | `crates/contracts/deploy::workload` (additive); App manifest v2; H42 `config.json` key `middleware` |
| **Edge contract growth**: per-track upstream groups, `Upstream::Director`, `Upstream::Peer`, the inner and peer listeners, release hosts, request holds, generation hashes, the provider upgrade verbs | `crates/contracts/edge`, `edge-caddy`, `edge-fake` |
| **Kubernetes mapping**: one Deployment and Service per track, weighted `backendRefs`, header matches, the cluster director | `k8s-render`, `kubernetes` plugin (H07) |

## 2. User scenarios

1. **Ten percent, then all (P1).** `web` deploys with `deploy.traffic.mode: ramp` (steps 10 %, 50 %, 100
   %; 5 minutes each). The new release starts beside the old one, takes 10 % of visitors, each of whom stays on it,
   passes its gates and is promoted; the old release leaves after the rollback window. *Test:* `node-sandbox`,
   `ever-one loadtest traffic`: zero failed requests.
2. **The ramp aborts itself (P1).** At 10 % the new release answers 8 % errors against 0.2 % on the old one: within 30
   s every key is back on the old release and the deployment reads `rolled_back`. *Test:* fault injection.
3. **Smoke test at 0 % (P1).** `mode: manual` stages the release with no traffic. CI calls production's own host with
   a signed override header and the release URL; then `ever-one traffic set web --weight 5`. *Test:* a forged override
   is ignored (control: a valid one reaches the release).
4. **Instant rollback (P1).** Five minutes after a promote, `ever-one traffic rollback web` flips the assignment: the
   previous release answers within 2 s, no rollout runs. *Test:* load test across the flip.
5. **Code before the cache (P1).** A site's build output declares a middleware function. It rewrites `/` to `/de` for
   German browsers; both pages are served from H39's cache. *Test:* `X-Ever-Cache: HIT` on both variants.
6. **A router app (P2).** `router` answers `Ever-Replay: resource=tenant-a`; the edge replays the request to
   `tenant-a`, which has no public route, and remembers the decision for the cookie. *Test:* second request skips
   `router`.
7. **A pool fails (P1).** `web` runs on pools `fra` and `hel`. `fra`'s instances die: requests arriving at `fra`'s
   edge are forwarded to `hel` within 15 s; DNS drops `fra` within 90 s. *Test:* two sandbox pools under load.
8. **A proxy upgrade that rolls itself back (P1).** A new edge provider version fails its health gate on node `fra-2`:
   the previous container takes the listeners back within 5 s and the fleet upgrade stops. *Test:* a provider image
   with an injected fault.
9. **A deploy that keeps sockets open (P2, phase B).** A chat app's WebSocket clients stay connected to the edge
   through a restart of the app. *Test:* 1,000 held connections across a rolling deploy, none closed.

## 3. Decisions

### 3.1 Ownership and the director

1. **A new plugin `traffic`** (no `token_prefixes`; ids `trk_` track, `tra_` assignment
   change, `rmp_` ramp, `rlu_` release URL, `rov_` override, `ehd_` hold, `eup_` edge upgrade). It depends on no
   plugin: it stages through `WorkloadTarget` (H03), moves the pointer through H10's `ReleasePointers` slot, reads
   gates through `MetricsStores` (H16), takes holds through `Scaling` (H38) and compiles its edge parts through
   `EdgeParts` (decision 3). It fills the new slot `Tracks` that H10's pipeline and the adapters read.
2. **The director is its own process**: `ever-one director`, one per edge node, supervised by the agent like H38's
   activator and H39's cache service (listening sockets handed over on update). The edge provider keeps TLS, ACME, the
   HTTPS and apex redirects, route `redirects[]` and the maintenance flag; a route with a director feature then goes
   to `Upstream::Director`. **Order on a request:** provider public listener → director stages `rules`, `access` (both
   H41's; absent without it, and then H06's gates run in the provider before the director, as H39 decision 3 says) →
   `release` → `pool` → `middleware` → the provider's **inner listener** (H06's headers and upstream choice,
   `Upstream::Cache` of H39) → the cache service → the **origin listener** (per-track upstream groups, H38's balancing
   and activator, H43's function header) → the workload. On the way back the director runs `replay` and `hold`. The
   decision path reads memory only: no database, no call to One, no lock held across an await; tables are swapped
   atomically. **Budget:** ≤ 1 ms added at p99 at 2,000 requests/s without middleware.
3. **A route enters the director only when it needs it**: its resource has more than one live track, a middleware, a
   pool set, `replay`, `realtime` or a hold, or H41 has a rule or protection in scope. Every other route is compiled
   exactly as before (golden provider configuration unchanged). **While the director is down** the provider sends a
   route marked `pass` (split, replay or pools only) straight to the inner listener and the stable release, and
   answers a route marked `fail` (middleware with `on_error: fail`, any H41 stage) with `503`, `Retry-After: 1`; the
   agent restarts the process within 1 s. Slot `EdgeParts` (`crates/contracts/edge`, additive): a plugin contributes
   route parts and its director table when H06 compiles a target's edge state.
4. **Nothing changes without it.** With the plugin off, `Tracks` is empty and H10 rolls unchanged. Capability key
   `traffic { tracks, split: none|weight|sticky, match[], override, middleware, replay, realtime, pools, hold }`
   (additive to H03 decision 7a). A `deploy.traffic.mode` other than `none`, a middleware, `replay` or `realtime` on a
   target without the key is **refused at placement, naming the key**: a canary that silently became a full cutover, or
   an access middleware that silently did not run, would be worse than a refusal.

### 3.2 Tracks and the assignment

5. **A track** is one release of one resource (and `ref_key`) that is running: `p_traffic.tracks (id, resource_id,
   release_id, role stable|candidate|tagged|standby, state staging|live|draining|retired, tag, replicas, expires_at)`.
   Exactly one `stable` (H10's pointer always names its release), at most one `candidate`, at most 8 `tagged` (no
   weight) and one `standby` (the previous stable, decision 9). A staged track passes the same readiness gates as a
   rollout (H05 decision 8, `assets_ready` of H39) before it is `live`; a track that never becomes ready leaves no
   trace in traffic. Releases named by a track are in H01's keep set.
6. **The assignment** is the row `p_traffic.assignments (resource_id, ref_key, version, weights { stable_bp,
   candidate_bp }, seed, sticky, match[], updated_by, updated_at)`: two weights in basis points that sum to 10,000.
   **A traffic deployment is an edit of this row**, never a change of a release. Every edit is one
   transaction (row, history row `tra_`, audit, outbox) followed by a push of the director table (`director.apply`,
   decision 44): at connected edge nodes within 2 s at p95, 10 s at most; a node that is offline keeps its last table
   and applies the newest on reconnect. The provider configuration is not reloaded for a weight change.
7. **Capacity follows share, capacity first.** One count per process stays the truth (`Process.replicas` or H38's
   desired count `N`); the tracks divide it: `count(track) = max(1, round(N × share))`, the stable track taking the
   remainder; a tagged track runs 1 instance. When a share rises the track is scaled and ready **before** the weight
   moves; when it falls the weight moves first. A split takes an H38 hold with `freeze: false` (additive): nothing
   sleeps or pauses, the autoscaler keeps working on the summed signals. Kinds without processes (`function`,
   asset-only `site`) cost nothing per track: H43 keeps the units of retained releases loaded and H39 the asset sets.
   On a single node a track that does not fit (`Capacity`) fails staging before any traffic moves, naming the memory
   short.
8. **Relation to H10.** `deploy.traffic.mode` (part of the release, so each release carries the plan it was shipped
   with):

   | Mode | The pipeline's `rollout` step | Pointer moves |
   |---|---|---|
   | `none` (default) | H10's `rolling` or `recreate`, unchanged | at `finish` |
   | `cutover` | stage the candidate at full count → gates → flip to 100 % in one edit | at the flip |
   | `ramp` | stage → child program `traffic.ramp` (decision 19) | at promote |
   | `manual` | stage at 0 %; the pipeline ends `staged`; people or API calls move weights | at `traffic.promote` |

   The pipeline keeps its queue (H10 decision 2): a newer deployment waits behind a running ramp (`on_new_deploy:
   queue`, default) or aborts it at its next step boundary and replaces the candidate (`replace`). H10's verification
   window and smoke checks run against the candidate through its track (they are the first gate); `auto_rollback` on a
   split is an abort. Deployment statuses gain `staged` and `ramping` (additive). Approvals (H23) apply where they
   did: before staging, and again at promote when the rule sets `at: promote`.
9. **Promote and instant rollback.** `traffic.promote` sets the candidate to 100 %, makes it `stable`, moves H10's
   pointer through `ReleasePointers::set` (additive slot: pointer, deployment row and event in one transaction, no
   pipeline) and keeps the old stable as `standby` for `rollback_window_seconds` (900; 0–86,400; kinds without
   processes: as long as H01 retains the release). **`traffic.rollback`** while a ready standby exists flips back in
   one edit: no build, no rollout, no restart, answered within the bound of decision 6; H23's
   `rollback_without_approval` applies. Without a standby it calls H10's `deployments.rollback` and says so ("rollout
   needed, about N seconds"). Configuration, bindings and schedules follow the release that serves (H10 decision 18,
   H43 decision 29).
10. **Retiring a track**: weight 0 → wait `drain_seconds` (60) for requests in flight (H05's drain) → stop →
    `retired`. Two classes of connection: requests get the deadline; upgraded connections
    (WebSocket, event streams, tunnels) are closed at once with code 1012 unless the route holds them at the edge
    (decision 32). Abort, promote, tag expiry and a superseding deployment all end in this one path.

### 3.3 Which release answers a request

11. **One function decides, in this order:** (1) a valid signed override; (2) a valid H39 pin (H39 decision 29: asset,
    image and non-navigation requests; a navigation only with an explicit header or query pin); (3) the first matching
    `match[]` rule; (4) the sticky bucket against the weights; (5) the stable release. It is `edge::release::choose`,
    shared by the director and H39's cache service, so both give the same answer. The director sends the result as
    `X-Ever-Route-Release: <release>;final` and the cache service takes it as it is; without a director H39 chooses by
    its own rules. Client copies of every internal header are stripped.
12. **Sticky keys.** `sticky.keys[]` (default `[cookie, address]`): `cookie` (the edge's own `__ever_bucket`),
    `cookie:<name>` or `header:<name>` (a key the app sets, for example an account id: the same person on every
    device, no session store), `address` (the client address of H06 decision 11; IPv6 by /64). The first key present
    is hashed: `bucket = u64_be(SHA-256(seed ‖ 0x00 ‖ key)[0..8]) mod 10,000`. The candidate owns buckets `[0,
    candidate_bp)`. **A key only ever moves forward while a ramp advances**: raising the weight extends the range and
    never moves a key back; only an abort or a manual decrease does. When the decision used `address` the edge sets
    `__ever_bucket=<bucket>.<seed8>` (`Secure; HttpOnly; SameSite=Lax; Max-Age=2592000`) so the client stays put when
    its address changes; the cookie exists only while a split is live. `seed` is new per candidate (`sticky.seed:
    per_split`, default) so the same visitors are not first in line every time; `fixed` keeps cohorts. `sticky.keys:
    []` splits per request (allowed only without H39 assets, with a warning).
13. **The signed override** pins any live track, tagged ones included, on the resource's ordinary hosts:
    `X-Ever-Release-Override: v1.<release id>.<expiry>.<key id>.<signature>` (Ed25519 by the environment's traffic
    key; nodes hold public keys only and verify offline). `traffic.overrides.mint { resource, release, ttl }` (1 h; ≤
    24 h) needs `traffic:deploy`, so an H23 **deploy token** with `deployer` on the environment may mint, a viewer may
    not; every mint is audited with the token id. A browser may send `?ever-release-override=<token>` once: the edge
    turns it into a host cookie for the token's life and redirects without the parameter. An invalid, expired or
    revoked token is ignored and counted. The override beats pins, rules and weights and never bypasses H41's rules or
    any gate.
14. **Canary by header or by weight, without a redeploy.** `match[]` (≤ 8): `{ header | cookie | query, name, value?,
    to: candidate | stable | tag:<tag> }`, first match wins; it is unsigned, so anyone who knows it can use it, and a
    tagged track is reachable by `match[]` only when the rule sets `open: true`. `traffic.set { weights?, match?,
    sticky? }` edits the assignment at any time in modes `manual` and `ramp` (a manual edit pauses the ramp).
15. **Pinned clients win over a split.** A navigation follows the split; H39 then sets its pin to the
    release that served the page, so that page's assets and API calls reach the same release even after the weights
    move or the ramp aborts, while that release is live or inside H39's window. After the track retires, H39's rule
    for an unservable pin applies (the stable release answers with `X-Ever-Skew: stale`). A resource without H39's
    `skew` keeps only the bucket guarantee, and the console says so on the split panel.

### 3.4 A private URL per release

16. **Host:** the resource's generated host (H06 decision 12) with `--<tag>` after the resource name, for example
    `one-web--r01hz3k9q-shop.ever.app` (one label, hash-shortened like spec 012, covered by the wildcard certificate
    where one exists, else issued on first use for existing URLs only). `<tag>` is `r<8 characters of the release id>`
    or a name given at tagging. Every request on that host is served by that release with `X-Robots-Tag: noindex`.
    **Lifetime:** a candidate has its URL while it lives; `traffic.releases.tag { release, tag?, ttl }` starts a
    tagged track for any retained release (24 h; ≤ 7 days, extendable; quota `traffic.tagged_tracks` 1 / 5 / 20 per
    resource); for kinds without processes every retained release has its URL for as long as it is retained.
17. **Access:** `release_urls.access: platform` (default: workspace members holding `traffic:read` on the environment)
    | `inherit` (the route's own gates) | `public`. A valid override token for the same release also opens the URL, so
    CI needs no browser session. With H41's `protection` plugin on, its policy for release URLs replaces this setting.
    The route's `public_paths` stay public. Preview instances (H12) have no release URLs: the preview host is already
    per ref.

### 3.5 Ramps

18. **The plan** `deploy.traffic.ramp { steps[] (1–10) { weight_pct, bake_seconds (300), advance: auto | manual },
    gates { error_rate_pct_max (5), error_ratio_max (2.0 × stable), latency_p95_ratio_max (1.5 × stable), min_requests
    (100), custom[] (≤ 4 H16 `MetricQuery` thresholds) }, on_fail: abort (default) | pause, stall_seconds (3,600) }`.
    The last step is 100 %. Presets in the console and CLI: `canary` (10, 50, 100), `linear` (25, 50, 75, 100),
    `blue-green` (= `cutover`).
19. **`traffic.ramp`** is an H02 program per resource (child of the pipeline): per step `capacity` (decision 7) →
    `shift` (edit the assignment) → `bake` (evaluate gates every 15 s; wait for `bake_seconds` and for `min_requests`
    on the candidate) → next step, or `promote` after the last. Semaphores `advance`, `pause`, `resume`, `abort`. A
    crash resumes at the step it was in; an edit is applied once (H02's idempotency key).
20. **Gates read H16** through `MetricsStores`: `edge_requests_rate`, `edge_upstream_errors_rate` and
    `edge_latency_ms` gain the label `release` (additive; the access line already carries it, H39 decision 38). Errors
    are upstream `5xx` and connect failures, not the app's `4xx`. Fewer than `min_requests` in the window is "no
    verdict": the step waits, and after `stall_seconds` the ramp pauses with `traffic.ramp_stalled` (a quiet app must
    not be promoted blind). The first failed gate acts at once; H10's crash-loop rule (decision 16) is always a gate.
    Without a metrics store the ramp advances on time and readiness only, and says so.
21. **Abort** sets the candidate to 0 in one edit (every key back on stable at once), retires the track (decision 10)
    and ends the deployment `rolled_back` with the gate that failed; **pause** keeps the weights. Manual steps wait
    for `traffic.advance` (needs `traffic:deploy`; H23's `ActionApprovals` in protected environments). A ramp lasts at
    most 7 days, then pauses.

### 3.6 Middleware: a function before routing

22. **Declaration.** `Workload.middleware { function, match[] (≤ 32 path patterns of H39's rule language), on_error:
    fail (default) | bypass, cpu_ms 50 (5–1,000), timeout_ms 2,000 (50–30,000) }`, part of the release. `function`
    names a unit of the same resource (a `function` resource, or a unit a framework build produced) or
    `<resource>/<unit>` in the same environment and ref: the same trust domain, as H43 decision 27 requires. One
    middleware per resource. H42's `config.json` key `middleware` (reserved there) takes the same object; an adapter
    that still runs middleware inside its server needs nothing.
23. **Where it runs.** After every access decision (H41's rules and protection, H06's gates) and after the release is
    chosen — the middleware of the release that will answer runs — and **before** H39's asset lookup and cache, on
    every matching request, hits included. Default `match`: everything except `/_ever/*`, the image endpoint and the
    release's `static.immutable[]` globs, so hashed assets never pay for it. It never runs for what the edge answers
    earlier (redirects, maintenance, denials, challenges, ACME).
24. **What it may do.** The director calls the unit's `fetch` handler in **middleware mode** over H43's invocation
    protocol, on the node's own socket when the runtime is there, else over the mesh. The request carries method, URL,
    headers and client facts (`ever-client-address`, `ever-client-country` when H41's geo data exists,
    `ever-release`), **no body**. The answer is one of: *pass* (`x-ever-middleware: next`; headers listed in
    `x-ever-middleware-request-headers` are set on the forwarded request, other headers are added to the final
    response); *rewrite* (`x-ever-middleware-rewrite: <path and query>`, same resource); *redirect* (a `3xx` with
    `Location`); *respond* (any other response, body ≤ 10 MiB, streamed). The SDK helpers `next()` and `rewrite()` are
    H44's. **With H39:** asset lookup and the cache key use the rewritten URL; a request header the middleware sets
    takes part in the key only when the route's `key[]` or the response's `Ever-Vary` names it; a *respond* answer is
    never stored and never wakes a sleeping workload.
25. **Budget and failure.** CPU per call `cpu_ms` (enforced by H43 decision 25), wall time `timeout_ms` (the
    director), at most 20 subrequests. A failure is an exception, a limit, a timeout or an unreachable runtime; a
    `5xx` the code returns on purpose is a *respond*. `fail` answers `502` with `X-Ever-Middleware: failed`; `bypass`
    continues as *pass*, and when half of 20 or more calls failed within 30 s the director skips the call for 10 s.
    Both are counted, logged and raise `traffic.middleware_failing` (once per release).
26. **Observability and meters.** Access lines gain `mw` (`next`, `rewrite`, `redirect`, `respond`, `bypass`,
    `failed`) and `mw_ms`; series `edge_middleware_total{outcome}`, `edge_middleware_ms{q}`. The unit's logs and usage
    are H43's (`FunctionRequests`, `FunctionCpuMs`): no new meter.

### 3.7 App-driven routing: the replay header

27. **`Route.replay { to[] (≤ 16), max_body_bytes 1,048,576 (≤ 16 MiB), max_hops 1 (≤ 3), cache: true }`**, part of
    the release, off by default. An app on that route may answer with `Ever-Replay: <target>[; state=<≤ 256 bytes>] [;
    timeout=<ms>][; fallback=self|fail]`. The edge discards that response and delivers the **original request** again,
    inside the installation, without a redirect. Targets: `instance=<id>` (the id each instance reads from
    `EVER_ONE_INSTANCE`), `elsewhere` (any other instance), `resource=<name>` (same environment and ref; it needs no
    public route), `pool=<name>` (a member of the pool set), each allowed only when `to[]` lists it. `region=` is
    reserved for H56 and answers `no_candidate` until then.
28. **The replayed request** carries `Ever-Replay-Src: instance=…; resource=…; pool=…; state=…; t=<ms>` (client copies
    stripped). The body is kept while it is first sent, in memory to 64 KiB, then in a file (mode `0600`, node cache
    directory, removed with the request); a body above `max_body_bytes` cannot be replayed. Upgrade requests may be
    replayed before the upgrade. **Failure:** no healthy candidate, timeout, a body too large or more than `max_hops`
    replays → with `fallback=self` the first instance gets the request once more with `Ever-Replay-Failed: <reason>`;
    otherwise `502` with the same header. `Ever-Replay*` headers never reach a client.
29. **The decision cache.** `Ever-Replay-Cache: key=path | cookie:<name> | header:<name>; ttl=<10–3,600 s>` on the
    replaying response makes the director send later requests with the same key straight to the target. Per node, at
    most 10,000 entries per route (least recently used first out); dropped when either side gets a new release or
    assignment, when the target has no ready instance (the request then goes to the first app again), and by
    `traffic.replay.purge`. It is an optimisation: the app stays the source of truth.
30. **Limits.** HTTP routes only; not combined with `Route.cache` on the same route (a cached answer would hide the
    router); replay to another workspace or environment is impossible; the hop count and source travel in signed
    internal headers between pools.

### 3.8 Holding requests and connections

31. **Request hold** (one queue, three uses). `traffic.hold { resource, seconds ≤ 300, reason }`
    makes the edge keep new requests of the resource in H38's activator queue (same bounds and answers as H38 decision
    23) until `traffic.release` or the timeout (`504`); `health_paths[]` keep answering `200`, so a load balancer in
    front does not eject the node. H10 uses it: `deploy.rollout.hold_requests: true` on a `recreate` or `singleton`
    process turns the gap of a restart into latency (additive). A hold is state of the route, sent like the
    maintenance flag, and survives a director restart.
32. **Realtime connection holding: contract in v1, implementation in phase B** (it is a connection broker of its own
    size). `Route.realtime { max_connections 10,000, max_message_bytes 65,536,
    attachment_bytes 4,096, idle_seconds 3,600 }`. The workload answers a WebSocket upgrade or an event-stream `GET`
    with an ordinary `200` and `Ever-Hold: websocket | stream; channels="a b"; attachment=<base64url>; keepalive=<s>`;
    the edge then completes the upgrade itself, keeps the client and subscribes it.
33. **Messages.** From a client: the edge posts batches (≤ 32 messages, ≤ 20 ms) to the route's path with
    `Ever-Realtime-Event: open | message | close`, `Ever-Connection-Id` and the attachment; the response may send
    messages back and change channels or the attachment. To clients: `POST $EVER_ONE_REALTIME_URL/publish { channel,
    messages[] }` (a workload identity token of H30, audience `ever-realtime`; binding kind `realtime` for functions,
    H44), delivered at most once to every subscriber on every edge node of the pool set within 100 ms at p95, over the
    mesh and the peer listeners, never through One. `GET …/channels/<name>` counts subscribers.
34. **What it guarantees.** Held connections survive deploys, restarts, track retirement and H38's sleep (a held
    connection is not in flight; a client message wakes the workload inside the wake hold). They end when their edge
    node restarts or drains (code 1012; streams get `retry:`), at `idle_seconds`, or on `close`. Pings are answered by
    the edge. Quota `traffic.realtime_connections` 100 / 10,000 / 100,000 per resource.

### 3.9 Failover between pools

35. **A pool set.** `placement.also[] { target, weight (100), priority (0) }` (≤ 7; additive to H01 decision 9) places
    one resource on further targets of kinds `node`, `node-pool` or `kubernetes` in the same installation. Only kinds
    without local data (`app`, `site`, `function`, `stack` without volumes, `zero-site`); data-bearing kinds are
    refused (replicas of data are H29's and H56's). A rollout or a staged track applies to every member and is `live`
    when every member that is not drained is ready; one failing member blocks it, named. **H56 seam:** H56 gives
    targets a region, groups members by it and adds global routing in front; this object and its health states are
    what H56 consumes, and `Ever-Replay: region=` is its to implement.
36. **Three policies** (`traffic.pools.policy`): `spread` (default: a request is served by the pool it arrived at
    while that pool is healthy; forwarded only on failure or overflow), `weighted` (every edge applies the weights by
    the sticky bucket, wherever the request arrived; exact shares for moving a service between pools), `failover` (the
    healthy pool with the lowest `priority` serves; others stand by with `standby_replicas`, default the same count,
    `0` with an H38 policy that may sleep).
37. **Forwarding** uses the **peer listener**: TCP 7443 on every edge node, HTTP/2 over mutual TLS with the nodes'
    identities (H04), open only to the addresses of peer edge nodes (H30's firewall). `Upstream::Peer` carries the
    original host, `X-Ever-Pool-Hop: 1` and the client address; a peer never forwards again. The mesh is not used (one
    tunnel per pair is the wrong data path for edge traffic). A member whose edge has no
    reachable address (tunnelled nodes) is `dns-only`: it serves what arrives and cannot receive forwards.
38. **Health.** Edge nodes probe each peer pool every 5 s on the peer listener and get ready counts per resource:
    unhealthy after 2 failures or a count of zero, healthy after 3 successes. One's view (links, readiness) drives DNS
    only (H26 decision 29: records of the edge nodes of healthy, undrained members). So failover inside the edge needs
    no control plane: ≤ 15 s for requests reaching a living edge, ≤ 90 s through DNS when a pool's edges are gone.
39. **Partial failure and drain.** *Fewer ready than desired:* in `weighted` the member's effective weight is scaled
    by `ready / desired`; in `spread` a pool whose instances are all at H38's `hard` limit overflows to a peer before
    it queues. *A forward fails:* a request with a safe method is retried once on another member; others answer `502`.
    *No healthy member:* any member with a ready instance serves; none → `503`, `Retry-After: 5`. *One unreachable:*
    edges continue on their probes and last tables. **`traffic.pools.drain { resource | target }`** sets a member's
    weight to 0: records leave DNS, its edges forward everything, requests in flight finish, the member keeps its
    instances until `undrain` or a placement change. H26's node drain is unchanged underneath.

### 3.10 The edge proxy's own lifecycle

40. **Generations.** For every `edge.apply` the agent records the hash of the state it rendered and, after loading,
    the hash of the provider's effective configuration read back through the admin socket, and reports `edge.status {
    generation, state_hash, effective_hash, provider_version, applied_at, drift }` on the link.
    `p_traffic.edge_generations` keeps the last 20 per node with their cause (deployment, assignment, certificate,
    rule set). A generation the provider refuses is never half-applied: the last good one keeps serving, the node
    reports `apply_failed` with the provider's message, the target reads `degraded` and the object that caused it
    fails in its own program.
41. **Drift.** Every 60 s the agent compares the provider's effective configuration and the director's table hash with
    what it rendered. A difference is re-applied at once and reported (`edge.drift`: which paths differed, never
    values). `traffic.edges.reapply` forces a full send.
42. **Upgrade with a health gate and automatic rollback** (`traffic.edge_upgrade`, an H02 program per node). `preflight`: verify
    the image signature (H30), start the new provider under a temporary name with no public listener, load and validate the current generation. `swap`: in a pool the node first leaves DNS and the
    peers' tables and drains; the new process binds the listeners (shared-port bind on a single node, so no request is
    refused), the old one stops accepting and drains for 30 s. `gate` (60 s): a TLS handshake per certificate, a probe
    of up to 20 sampled routes against their status class before the swap, and the `5xx` ratio at most one point above
    the baseline. `commit` removes the old container and keeps its image 7 days. **Any failure** restores the previous
    container and listeners within 5 s. The agent keeps the step in a state file, so a crash or a reboot in the middle
    is repaired at start without One (`edge.recover`).
43. **Fleet order.** `traffic.edge_fleet_upgrade` walks a pool or an installation one edge node at a time (single
    nodes last), inside each node's `MaintenanceWindow` (H02's gate), and stops at the first rollback. The provider
    image is pinned per One release (`edge.provider_image`); the director, activator and cache service update with the
    agent by socket hand-over and are not part of this program.

### 3.11 Protocols, Kubernetes, single node

44. **Protocols.** Client side: HTTP/1.1, HTTP/2, HTTP/3 (the provider ends them); the director speaks HTTP/1.1 and
    h2c on unix sockets and streams bodies. **gRPC:** a call is a request; a stream stays on its track for its life;
    refusals use `grpc-status: 14`. **WebSocket and event streams:** the upgrade or first request is assigned, the
    connection stays on that track until closed (decision 10). **Raw TCP** (H06 L4 routes, any `tls` mode):
    `L4Route.tracks[]` splits by connection with the client address as key; no override, middleware or replay. **UDP**
    follows the stable release only. Agent command `director.apply { generation, table }` (additive, advertised in
    `hello`) carries assignments, keys, replay and pool tables apart from the provider configuration.
45. **Kubernetes.** A track is a Deployment `<resource>-<process>-<rel8>` and a Service selected by
    `one.ever.co/release`. *Native* (any mode with Gateway API): `HTTPRoute.backendRefs[].weight` for the weights and
    header or query matches for `match[]` and release hosts — **no stickiness, no signed override, no middleware, no
    replay** (`split: weight`); asking for them there is refused at plan, named (H07 decision 15's rule). *With the
    cluster director* (`Deployment ever-one-director`, two replicas, in `agent` and `in-cluster` modes; the route's
    backend is its Service): everything in this spec except decision 42, because the cluster's gateway is not One's to
    upgrade. Ingress-only clusters split only with the cluster director. `gitops` targets refuse `deploy.traffic` (a
    weight change would be a pull request per step). A cluster may be a pool-set member: it receives forwards on its
    public gateway and is `dns-only` for sending.
46. **A single node** runs all of it: tracks are extra containers, the director is one process, an upgrade uses the
    shared-port swap, a pool set needs a second target. Nothing here needs a service of Ever's.

### 3.12 Limits, meters, events, audit

47. **Limits** (through `Quotas`; Hobby / Pro / Enterprise): `traffic.tagged_tracks` 1 / 5 / 20,
    `traffic.pool_members` 1 / 3 / 8, `traffic.realtime_connections` (decision 34), `traffic.ramp_steps` 10.
    **Meters:** no new priced meter. Track instances are ordinary `WorkloadMinutes` (a split costs the time of its
    extra instances and the plan preview says how many); middleware is H43's; bytes forwarded between pools on
    Ever-managed capacity are `EgressBytes` at cost; held connections are counted (`traffic.usage`) and zero-rated.
48. **Events** (H17 category `traffic`; topic `traffic:<workspace>`): `traffic.staged`, `step_advanced`, `promoted`
    [info], `paused`, `ramp_stalled`, `gate_failed`, `aborted`, `rolled_back`, `middleware_failing` [warning],
    `pool_unhealthy` [critical] (`pool_recovered` resolves), `pool_drained`, `hold_started|released|expired`,
    `edge.upgraded` [info], `edge.upgrade_rolled_back`, `edge.drift` [warning], `edge.apply_failed` [critical].
    Allow-listed fields: `id, resource_id, environment_id, release_id, kind, weights, step, pool, node, reason, at`.
49. **Audit.** Every edit of an assignment, mint of an override, tag, hold, drain and upgrade writes an audit row with
    H23's scope columns; automatic steps of a ramp go to the history (`tra_`) and H16's timeline.

### 3.13 Surfaces (constitution IX)

50. **Actions:** `traffic.status`, `history`, `set`, `advance`, `pause`, `resume`, `abort`, `promote`, `rollback`,
    `traffic.releases.tag|untag|list`, `traffic.overrides.mint|revoke|list`, `traffic.hold`, `release`,
    `traffic.replay.purge`, `traffic.pools.status|drain|undrain`, `traffic.usage`, `traffic.edges.list|get|reapply|
    upgrade|fleet_upgrade`; the policy (`deploy.traffic`, `middleware`, `replay`, `realtime`, `placement.also`) is
    edited with `resources.update`. **REST:** `/v1/traffic/resources/{id}[/history|/set|/advance|/pause|/resume|
    /abort|/promote|/rollback|/hold|/release|/tags|/overrides|/replay-cache|/pools[/{target}/drain|/undrain]]`,
    `/v1/traffic/usage`, `/v1/traffic/edges[/{node}[/reapply|/upgrade]]`, `/v1/traffic/edge-upgrades[/{id}]`. **CLI:**
    `ever-one traffic status|set|advance|pause|resume|abort|promote|rollback|tag|untag|override|hold| release|history
    <resource>`, `ever-one traffic pools status|drain|undrain`, `ever-one edge list|status|reapply| upgrade`. **MCP**
    tools for each (`destructiveHint` on `abort`, `rollback`, `drain`, `hold`, `upgrade`). Actions write state and
    signal programs; none calls a target (H02 decision 10a). **Permissions** (`hosting_verbs`): `traffic:read`,
    `traffic:deploy` (weights, ramp control, promote, rollback, hold, tag, override, pool drain), `traffic:manage`
    (edge reapply and upgrades).
51. **Console** (`packages/plugins/traffic`): a **Traffic** panel on the resource page (H25 `resourceTabs`): the live
    split as two bars with requests, error rate and p95 per release (kit `TimeChart`); the ramp timeline (steps, bake
    clocks, gate values against thresholds, who advanced); buttons Advance, Pause, Abort, Promote and **Roll back
    now** (one click plus a confirm that names both releases; greyed with the reason when no standby exists); tracks
    with their release URLs, tags, overrides and expiry; the pool-set map with health, weights and Drain; middleware
    and replay counters. The deployment page shows `staged` and `ramping` with a link here; the canvas draws a split
    as two shares on the resource node. The Servers page gains an Edge card per node (provider version, generation,
    drift, last upgrade, Upgrade).

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/plugins/traffic` | T4 | new: `p_traffic`, programs, consumers, gates, signing keys, quotas, actions, HTTP surface, topic |
| `crates/contracts/edge` | T1 | `HttpRoute.tracks\|director\|hold\|release_host`, `L4Route.tracks`, `Upstream::Director\|Peer`, `EdgeState.director\|peers`, `EdgeStatus`; modules `director` (stages, tables), `release` (`choose`, `bucket`), `replay`, `realtime`; slot `EdgeParts`; provider verbs `effective_config`, `version`, `prepare`, `swap`, `restore`; constants; conformance T1–T24 |
| `crates/contracts/deploy` | T1 | `workload`: `Middleware`, `RouteReplay`, `RouteRealtime`; module `tracks` (slot `Tracks`, `TrackRef`, `TrackShare`); `workload_target`: `stage_track`, `retire_track`, `ScaleRequest.track`, capability key `traffic`, `ProcessObserved.track`; slot `ReleasePointers` |
| `crates/contracts/resources`, `crates/plugins/resources` | T1 / T4 | `deploy.traffic` schema; `placement.also[]`; keep set reads `Tracks` |
| `crates/contracts/node-proto` | T1 | `apply.tracks[]`; commands `director.apply`, `edge.status`, `edge.upgrade`, `edge.recover`, `route.hold`; frames `edge.status`, `peer.health` |
| `crates/runner-agent`, `crates/server` | T2 / T5 | agent modules `director` (supervision, tables), `edge_lifecycle`, `peers`; subcommand `ever-one director`; CLI; `loadtest traffic` |
| `crates/plugins/{edge-caddy,edge-fake}` | T4 | inner and peer listeners, per-track upstream groups, director upstream with `pass` and `fail`, upgrade verbs; the fake's in-memory director |
| `crates/plugins/{deployments,target-node,compute,kubernetes,deploy-fake,functions}`, `crates/k8s-render`, `crates/compute-conformance` | T4 / T2 / T6 | pipeline steps `stage` and `ramp`, `ReleasePointers`, `hold_requests`; tracks on nodes, pools and clusters; middleware mode in the function router; scenarios of plan §6 |
| `packages/plugins/traffic` | — | Traffic panel, ramp timeline, pool map, Edge card |

## 5. Surfaces

See decisions 50 and 51. Lists are keyset-paginated; the panel is live on `traffic:<workspace>` and reads H16's store
for the per-release series.

## 6. Acceptance criteria

- **A-H40-1** Additive: golden workload hashes and golden provider configurations recorded before this spec are
  unchanged for a resource that uses none of it; an adapter implementing neither track verb compiles and passes the
  base suite; with the plugin off H10's pipeline behaves as before (its suite unchanged).
- **A-H40-2** `choose` equals a reference implementation over 100,000 generated requests and assignments, in the
  director and in the cache service; the order of decision 11 holds case by case; internal headers sent by a client
  are stripped (control: the same header from the director is honoured).
- **A-H40-3** With 100,000 distinct keys the candidate's share is within 0.5 points of each weight; raising the weight
  moves no key back (0 of 100,000); an abort moves every key back in one table version; the same key gets the same
  answer on two nodes and on the fake.
- **A-H40-4** Scenario 1 on `node-sandbox`: capacity is ready before each shift; the pointer moves only at promote;
  the standby leaves after the window. A crash at every step of `traffic.ramp` applies each edit once.
- **A-H40-5** Scenario 2: a failing gate aborts within 30 s; below `min_requests` the step waits and pauses at
  `stall_seconds`; without a metrics store the ramp says "time and readiness only".
- **A-H40-6** Scenario 3: a forged, expired, revoked or wrong-environment override is ignored (control: valid); a
  viewer cannot mint, a deploy token with `deployer` can, and the mint is audited; the override never passes a gate it
  would not pass without it.
- **A-H40-7** Scenario 4: rollback with a standby answers from the previous release within 2 s at p95 and runs no
  rollout; without a standby it starts H10's rollback and says so; schedules and configuration follow the pointer.
- **A-H40-8** Release URLs: one per live track and per tag; anonymous → sign-in, member → 200, a valid override token
  → 200; the URL is gone after retirement; labels ≤ 63 characters for 10,000 random names.
- **A-H40-9** With H39: a page loaded from the candidate gets its assets and API calls from the candidate after an
  abort while the track lives, then the skew header; a navigation follows the split.
- **A-H40-10** Middleware: each outcome of decision 24 on the fake and on the real runtime; it runs after a denial
  would have happened (a gated route's middleware sees no anonymous request) and before the cache (scenario 5); the
  CPU and wall limits end a call; `fail` and `bypass` answer as written; the breaker opens and closes.
- **A-H40-11** Replay: each target; `Ever-Replay-Src` present, forged copies stripped; each failure reason with
  `fallback=self` and without; a 2 MiB body with the default limit is refused; the decision cache hits, and drops on a
  new release and when the target is not ready; two hops are refused at `max_hops 1`.
- **A-H40-12** Request hold: 200 requests arriving during a 10 s hold all succeed after `release`; an expired hold
  answers `504`; `health_paths` answer `200` throughout; a `recreate` deploy with `hold_requests` fails no request.
- **A-H40-13** Pool set (scenario 7): edge-level failover ≤ 15 s and DNS ≤ 90 s; `weighted` shares within 1 point;
  overflow at `hard`; a drained member receives no new request and loses none in flight; with One stopped, failover
  still happens; a peer never forwards a forwarded request; the peer port refuses a non-peer certificate.
- **A-H40-14** Generations: a refused configuration leaves the last good one serving and fails its cause; a
  hand-edited provider configuration is re-applied within 60 s and reported as drift (control: no drift, no event).
- **A-H40-15** Scenario 8: the gate failure restores the previous container within 5 s and stops the fleet upgrade; a
  kill of the agent at each step is repaired at start with the link down; a good upgrade drops no request.
- **A-H40-16** Protocols: a gRPC stream and a WebSocket stay on their track through a weight change and end with their
  codes at retirement; TCP splits by connection within 2 points over 10,000 connections; UDP follows stable.
- **A-H40-17** Kubernetes: native mode renders the golden `HTTPRoute` (weights, matches) and refuses stickiness,
  override and middleware by name; with the cluster director scenarios 1–3 pass on `kube-sandbox`; `gitops` refuses
  `deploy.traffic`.
- **A-H40-18** While the director is stopped, a `pass` route serves the stable release and a `fail` route answers
  `503`; it is restarted within 1 s; a director update by socket hand-over drops no request.
- **A-H40-19** `ever-one loadtest traffic`: 2,000 requests/s through a five-step ramp, an abort, a second ramp, a
  promote and an instant rollback: **zero failed requests**, ≤ 1 ms added at p99, table changes applied on every node
  within 2 s at p95.
- **A-H40-20** Phase B: scenario 9; publish reaches 10,000 subscribers on three edge nodes within 100 ms at p95; a
  client message wakes a sleeping workload; an edge restart closes with 1012.
- **A-H40-21** Events carry only allow-listed fields; every action answers on REST, CLI and MCP; no action route calls
  a target or an agent fake (H02's route check); quotas refuse a sixth tag and a fourth pool member on Pro.

## 8. Not in this spec

Replacing instances, release commands, the pointer and history (H10); pins, assets and the cache (H39); the function
runtime and its limits (H43); the rule engine, bot policy, challenges and deployment protection, which run as director
stages (H41); regions, global routing, `region=` replay, read and write splits by cookie (H56); custom hostnames at
scale (H47); rollout waves across tenants (H20); feature flags (H44); alert rules and the metrics store (H16); splits
between more than two weighted releases and experiments with statistics (later).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H40-1 | The director: part of the edge provider or its own process | Its own process, shared with H41's stages; an `edge-native` provider may absorb it, the activator and the cache service. |
| Q-H40-2 | Weighted releases at once | Two (stable and candidate) plus 8 tagged at 0 %; more needs a later schema version. |
| Q-H40-3 | Default traffic mode | `none`: H10's rolling update. Kinds without processes flip a pointer. |
| Q-H40-4 | How long the old release is kept ready after a promote | 15 minutes at its count (0 s – 24 h); it costs instance time and the plan preview says so. |
| Q-H40-5 | A newer deployment during a ramp | It queues (H10's rule); `replace` is a per-resource opt-in. |
| Q-H40-6 | Promotion of a quiet app | None below `min_requests`: the ramp waits, then pauses after an hour. |
| Q-H40-7 | Middleware failure policy and budget | `fail`, 50 ms CPU, 2 s wall time, no request body. |
| Q-H40-8 | Realtime connection holding | The contract is in v1; the broker is phase B. |
| Q-H40-9 | A progressive-delivery controller in the cluster | Not wrapped: native Gateway API weights or the cluster director. |
| Q-H40-10 | Pool policy default and the forwarding path | `spread`; mutual TLS on a peer port, not the mesh. |
| Q-H40-11 | A client steering to an instance or pool by request header | Refused: only the app may steer, through replay. |
| Q-H40-12 | Who upgrades the edge provider, and when | One, node by node inside maintenance windows, when a One release pins a new image; `traffic.edges.upgrade` on demand. |

## 10. Constitution check

I (one plugin; the `edge` contract with `edge-caddy` and `edge-fake`; slots, no sibling edges) ✓ · II (`ed25519-dalek`
BSD-3-Clause, `arc-swap` and `hyper` MIT/Apache-2.0; the provider stays a separate Apache-2.0 process) ✓ · III
(weights and keys only; no request content stored; time-only billing; policies export with the manifest) ✓ · IV (every
edit through the outbox) ✓ · V (A-H40-19) ✓ · VI ✓ · VII (a control for every absence; fake and real provider) ✓ ·
VIII (one node, Postgres only; no service of ours) ✓ · IX (decision 50) ✓ · XII (phase B is marked; native Kubernetes
limits are named) ✓ · XIII (D-H0) ✓.

## 11. Additions to other specs

| Spec | What is added (additive) |
|---|---|
| H01 | workload fields `middleware`, `Route.replay`, `Route.realtime`; `placement.also[]`; `Releases::keep_set` includes releases named by a track |
| H03 | capability key `traffic`; `stage_track`, `retire_track`, `ScaleRequest.track`; `observe` per track; the rollout applies to every member of `placement.also` |
| H04, H05 | `node-proto`: `apply.tracks[]`, `director.apply`, `edge.status\|upgrade\|recover`, `route.hold`, `peer.health`; containers named per track; the two drain classes |
| H06 | the edge contract growth of §4; inner and peer listeners; release hosts in generated zones; `hold` beside the maintenance flag; slot `EdgeParts` |
| H07 | Deployment and Service per track; `HTTPRoute` weights and matches; `Deployment ever-one-director`; the refusals of decision 45 |
| H09 | reserved variables `EVER_ONE_RELEASE`, `EVER_ONE_INSTANCE`, `EVER_ONE_POOL`, `EVER_ONE_REALTIME_URL` |
| H10 | `deploy.traffic`; pipeline steps `stage` and `ramp`; statuses `staged`, `ramping`; slot `ReleasePointers`; `rollout.hold_requests`; approval rule field `at: promote` (with H23) |
| H12 | preview instances default to `mode: none` and have no release URLs |
| H16, H17 | label `release` and `pool` on the edge series; access-line fields `track`, `mw`, `mw_ms`, `replay`, `pool`; middleware series; category `traffic` and decision 48's events |
| H23 | `traffic:*` tokens by verb; deploy tokens may mint overrides; `ActionApprovals` on advance, promote and rollback |
| H24, H25 | quota keys of decision 47; `resourceTabs` entry `traffic`, the canvas split, the Edge card |
| H26, H30 | pool sets in DNS publication; peer port 7443 and its firewall rule; edge drain before an upgrade |
| H38 | `Hold.freeze` (default true); the activator serves request holds; track shares when adapters read `Scaling::desired` |
| H39 | `X-Ever-Route-Release …;final`; the shared `choose`; middleware runs before the cache service and its rewrite is the URL the service sees |
| H42, H43, H44 | `config.json` key `middleware`; invocation mode `middleware` and a node-local invocation endpoint for the director; SDK helpers `next()`, `rewrite()` and binding kind `realtime` |
| H56 | consumes pool sets and their health; implements `Ever-Replay: region=` and global routing in front |
