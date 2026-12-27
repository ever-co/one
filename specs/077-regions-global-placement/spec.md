# Spec H56: Regions and global placement — one resource in several regions, visitors sent to the nearest healthy one, data kept where it may live

**Parents:** [H40](../061-traffic-management/spec.md) (pool sets, the peer listener, the replay header: `region=` is
reserved for this spec), [H26](../047-node-pools/spec.md) (scheduler, internal DNS, pool edge),
[H27](../048-cloud-providers/spec.md) (region catalogue), [H29](../050-postgres-ha-pitr/spec.md) (read replicas),
[H03](../024-compute-targets/spec.md) (placement validation), [H47](../068-connectivity/spec.md) (gateways, tunnels);
the H56 row of the [README](../hosting/README.md).

---

## 1. What this adds

H40 can place one resource on several targets and fail over between them. It does not know where a target is. H56
adds the place.

| Piece | Where |
|---|---|
| **Regions**: objects that group targets, with a location and jurisdiction labels | new plugin `regions` (`p_regions`); contract `crates/contracts/regions` |
| **`placement.regions`**: primary region, replicas per region, ordered fallbacks, rollout order | H01 field (additive), compiled to H40's pool set |
| **Global routing by DNS**: nearest healthy region, low TTL, health-checked | `dns` contract growth; providers `dns-route53` (policies), new `dns-ever` (One's own responder), `dns-fake` |
| **Region target of the replay header**, write forwarding, a region preference header | H40's director tables |
| **Latency measurement** and the scheduler's proximity term | agent command `latency.probe`; `crates/scheduler` |
| **Jurisdiction labels** on data, enforced at placement, replication, backup and move | slot `Jurisdictions` |
| **Region drain, evacuation and bring-back** | programs `regions.drain`, `regions.undrain` |

## 2. User scenarios

1. **Two regions, nearest wins (P1).** `web` sets `placement.regions { primary: eu-fra, in: { eu-fra,
   us-east } }`. A visitor in Europe is answered by `eu-fra`, one in America by `us-east`; `Ever-Region` says which.
   *Test:* `dns-fake` with client locations; live tier on one real DNS provider sandbox.
2. **A region stops (P1).** All of `us-east` is powered off: within 30 s its records are gone and
   American visitors are served by `eu-fra`. *Test:* two-region `node-sandbox`, fake clock for DNS, real probes.
3. **A write goes to the primary (P1).** A `POST` reaches `us-east`; the app answers `Ever-Replay:
   region=primary`; the request is delivered again in `eu-fra` and the client sees one response. *Test:* replay
   counters per region; control: a `GET` stays local.
4. **One install, one region (P1).** A self-hosted server never sees the word region and every earlier test passes.
5. **Data stays in the EU (P1).** Database `db` carries `jurisdiction: [eu]`. A read replica in `us-east`, a backup
   to a bucket there and a preview copy placed there are each refused, naming the label. *Test:* refusal matrix on
   the H13, H15, H29 and H34 fakes; control: an `eu` region is accepted.
6. **Near the database (P2).** `api` is bound to `db`; on a pool with nodes at 1 ms and 40 ms from `db`'s primary the
   scheduler picks the near node and the explanation shows the term. *Test:* scheduler property test.
7. **Drain a region (P2).** `ever-one regions drain us-east` first shows that `eu-fra` needs two more instances,
   starts them, moves traffic, then stops `us-east`; `undrain` brings it back in steps. *Test:* load generator, zero
   failed requests.

## 3. Decisions

### 3.1 Regions

1. **A new plugin `regions`** (ids `rgn_` region, `rgo_` region operation; no `token_prefixes`), depending on no
   plugin. It fills slots `Regions` and `Jurisdictions` and writes pool sets through `resources`' placement and
   H40's `Tracks`; it reads `TargetDirectory`, `MetricsStores`, `DnsProviders`, `PoolScheduler`.
2. **A region** is `{ code (^[a-z][a-z0-9-]{1,23}$), name, scope: installation | workspace, country, lat, lon,
   jurisdictions[], state: active | draining | evacuated | disabled, maintenance (H01 `MaintenanceWindow`) }`. It
   groups targets: nodes, pools, clusters, VM hosts and the edge and relay nodes among them.
3. **Built-in and operator-defined.** Every installation has the built-in region `default`. A catalogue shipped as
   data gives code, place, coordinates and labels for the regions of H27's providers, so a provisioned server lands
   in a region without typing. Staff define installation regions (offered to every workspace); a workspace admin
   defines regions for its own servers and clusters.
4. **Membership is per target.** A node's region is its label `ever.region` (H04 decision 18), set from the provider
   region at provisioning (H27), from an H31 location, or by a person; a target's region is that of its nodes; a
   target without one is in `default`. A pool whose nodes carry different regions is `spanning`: H26 keeps
   scheduling it, and it cannot be a member of `placement.regions`.
5. **One implicit region changes nothing.** With only `default`, no region field is shown or required, DNS and
   edges are compiled as before (golden files unchanged) and every check of this spec passes trivially.
6. **Private traffic between regions rides region links**: an H47 external network of kind `wireguard` that One
   creates between the gateways of two targets of one workspace (both ends are ours, so keys and routes are
   automatic; pool ranges are allocated per region so they never overlap). Replication, internal names and binding
   calls use it. Edge traffic does not: it uses H40's peer listener.

### 3.2 Placement across regions

7. **`placement.regions { primary, in: { <code>: { replicas?, target? } }, fallback[], order }`** (additive to H01
   decision 9). One compiles it into H40's pool set (`placement.also[]`, policy `spread`), one member per region;
   H40 keeps staging, health and forwarding. Without the field a resource lives in the region of its target.
8. **The target in a region** is `in.<code>.target`, else the environment's default target for that region
   (`regions.defaults.set { environment, region, target }`), else a refusal that names the region. `primary: auto`
   picks, once at creation, the region with the lowest measured latency to the resource's bound data (decision 26).
9. **Counts.** `Process.replicas` is the count in each region; `in.<code>.replicas` overrides it. H38's policy runs
   per region with its own signals; `min` applies in every region unless `autoscale.min_in: primary`. A region may
   sleep on its own.
10. **Global and per region.**

    | Global: one per resource | Per region |
    |---|---|
    | release, workload, routes and hosts, traffic split (H40), bindings, variables, deployment history | instances and their count, autoscaler state, volumes, caches and upper tier, read replicas, the activator queue, edge nodes |

11. **Rollout order** (`placement.regions.order`): `staged` (default: the region with the least traffic in the last
    hour first, the primary last, one at a time, H10's health gate and a 120 s bake between regions), `primary_first`
    or `parallel`. Release commands (H10) run once, in the primary region, before any region rolls. A failing
    region halts the rollout and H10 rolls back the regions already changed. A member that is a cluster follows the
    same order.
12. **Configuration and secrets.** Variables stay environment-scoped; a value may carry per-region overrides
    (`regions: { <code>: value }`, additive to H09). Reserved: `EVER_ONE_REGION`, `EVER_ONE_PRIMARY_REGION`,
    `EVER_ONE_REGIONS`. Secrets are sealed to each node just in time (H30); no secret store is replicated between
    regions. A rotation redeploys in decision 11's order.

### 3.3 Global routing

13. **Names.** A multi-region resource gets a global name `<resource>-<project>.g.<zone>` and one name per region
    `<resource>-<project>.<code>.g.<zone>`. Generated hosts and custom domains (by CNAME) point at the global name,
    so a customer's DNS host needs no routing feature.
14. **DNS first, in three tiers**, chosen per zone (`regions.routing.set`):

    | Tier | How | Nearest? | Needs |
    |---|---|---|---|
    | `plain` | A and AAAA records of the edge nodes of healthy regions | no (failover only) | any writable `dns` provider |
    | `policy` | the provider's own latency or geo record sets with our health state | yes | `dns` capability `routing[]` (`dns-route53` first) |
    | `responder` | `dns-ever`: One's authoritative responder on edge nodes of at least two regions, for a delegated `g.<zone>` | yes | an NS delegation |

    The `dns` contract grows `capabilities().routing` and `upsert_routed { name, sets[{ region, values[], geo,
    weight, healthy }], ttl }` (default `Unsupported`); `dns-fake` implements all of it.
15. **How `responder` picks.** The client subnet option, else the resolver's address → H41's `geo` → coordinates →
    regions ordered by measured latency where known, else by distance; it answers the first healthy region's edge
    addresses with TTL 15 s. Without geo data it answers all healthy regions (`plain` behaviour). `hickory-server`
    (MIT/Apache-2.0) is already a dependency of H26.
16. **Health.** A region is healthy for a resource when it has a ready instance there and one of its edge nodes
    answers the probe. One probes every 5 s; edge nodes of other regions probe on H40's peer listener. Records are
    withdrawn after 2 failures seen by One **and** by one peer region, or when the region reports zero ready
    instances; a region One cannot reach while a peer can stays published (`control_unreachable`). The last healthy
    region is never withdrawn.
17. **Failover targets.** At most 15 s for a request that reaches a living edge (H40 decision 38); at most 30 s
    through DNS (10 s detection, TTL 15 s) for clients whose resolver honours the TTL, which the page states.
18. **Other fronts.** `provider-lb`: a provider's global load balancer where H27 reports `global_load_balancer`
    (phase C). `external`: the user's own steering layer in front uses the per-region names and
    `/v1/regions/health`. `anycast`: reserved, "Ever cloud only, later" (own address space and upstream sessions).
19. **The edge-to-edge hop.** When the arriving region has no instance that can take the request (none healthy, or
    all at H38's hard limit), its edge forwards on the peer listener to the next region of `fallback[]`, else the
    nearest by latency. A region that failed for a resource is skipped for 10 s. A sleeping region wakes in the
    background while a running region serves the request (`wake: detour`, default; `local` holds it instead).
20. **Stickiness.** H40's sticky split keys give the same release in every region. `Route.affinity { region: none |
    cookie, ttl_seconds 3,600 }` keeps a client on the region that first served it (signed cookie `ever-region`);
    the arriving edge forwards there while it is healthy. Default `none`.
21. **State is partitioned by region.** Director and DNS tables are pushed region by region, each with its own
    generation, starting with the region of least traffic; a region whose edges reject a table stops the push.
    Edges keep serving from their last tables when One or another region is unreachable.

### 3.4 Replay and region preference

22. **`Ever-Replay: region=<code>[,<code>…] | primary | any`** implements H40 decision 27's reserved target, allowed
    when `Route.replay.to[]` lists `region`. The request goes over the peer listener to that region's edge, which
    picks an instance; `Ever-Replay-Src` gains `region=`. H40's body limit, hop count (`max_hops` ≤ 3 counts region
    replays), `fallback=` and the decision cache apply unchanged; a replay to the serving region is delivered
    locally; cache entries for a region are dropped when it turns unhealthy.
23. **Writes without the header.** `Route.writes { to: primary, methods: [POST, PUT, PATCH, DELETE],
    affinity_seconds: 5 }`: the edge sends those methods to the primary region and sets signed cookie `ever-writer`
    so the same client reads from the primary for that long. Off by default; for apps that cannot emit the header.
24. **A request header to prefer a region.** `Ever-Prefer-Region: <code>[,<code>…][; force]` is honoured when
    `Route.region_preference` is `signed` (default: the request also carries a valid H40 override token) or `open`;
    `off` ignores it. `force` answers `503 region_unavailable` instead of falling back. It serves uploads larger
    than the replay body limit.
25. **`Ever-Region: <code>`** is added to every response of a multi-region resource, and `region` to the access
    line. `Ever-*` routing headers from clients are removed unless decision 24 admits them.

### 3.5 Placement by latency and jurisdiction

26. **Measurement.** Agent command `latency.probe { targets[] }` (additive): one elected node per target opens five
    TCP connections every 5 minutes to one node of every other target of the workspace, to the nodes that hold its
    bound data, and to hosts named in `placement.near[] { host, port }`; inside a pool each node samples 8 peers
    per round. The median round-trip time is kept in `p_regions.latency` (smoothed, with hourly history for 7 days).
27. **The scheduler term.** `crates/scheduler` gains score `proximity` (0–100, weight 30, only for processes with
    bound data resources): `100 × (1 − rtt ÷ 200 ms)`, floored at 0, averaged over the bound resources' primaries.
    Latency is part of the snapshot, so the function stays pure and the explanation shows the term.
28. **Advice, never a move.** `regions.recommend { resource }` compares the current placement with the measured
    best and shows the gain; One does not move a running resource by itself.
29. **Jurisdiction labels.** A region carries labels (`eu`, `eea`, `us`, `uk`, a country code, or the operator's
    own). A data-bearing resource (databases, volumes, H44 stores, buckets) may set `jurisdiction: [<label>…]`,
    inherited from an environment or workspace default. Every copy of its data may live only in regions that carry
    one of the labels.
30. **Enforced through slot `Jurisdictions::allow(resource, region) -> Result`**, called by:

    | Caller | What is checked |
    |---|---|
    | H03 placement validation (additive hook `PlacementChecks`) and the scheduler filter `jurisdiction` | where the resource and its replicas run |
    | H29 | standbys, read replicas, the second archive destination |
    | H15, H13 | backup destinations, snapshot archives, volume moves |
    | H34, H44 | bucket locations, replication rules, where a store's backing lives |
    | H12 | preview copies and forks (a preview cannot loosen a label) |

    A refusal names the resource, the label and the region, and writes an audit row. H03's `allowed_regions[]`
    stays the workspace-wide rule above it.
31. **Scope of the promise.** Labels bind data at rest. `jurisdiction.strict: true` on an environment also keeps its
    instances, caches, logs and region-to-region forwards inside the label's regions. `regions.jurisdiction.report`
    lists each labelled resource and where every copy is. One's own database holds no tenant data (H44 decision 2).

### 3.6 Data across regions

32. **Read replicas near readers.** `database.read_regions: [<code>…]` creates one H29 read replica in each region
    over a region link. `<db>-ro.<env>.internal` and `${{ db.read_url }}` resolve to the replica of the caller's
    region, else to the nearest healthy one, else to the primary; H29's lag guard removes a lagging replica.
33. **Internal names.** `<resource>.<env>.internal` answers endpoints of the caller's region first and those of
    fallback regions only when none is ready locally; `<code>.<resource>.<env>.internal` pins a region (additive to
    H26 decision 22).
34. **Volumes are pinned to a region** (H13: a volume is on one node). A kind with volumes is accepted in several
    regions only with `volumes.per_region: independent`, which gives each region its own empty volume; the form
    says that nothing is copied between them. Moving a volume to another region is H13's verified copy over the
    region link, with a time estimate from measured throughput; a lazy clone is a later H13 capability.
35. **Caches.** Each region has its own cache and upper tier (H39 decision 16, `auto` on pools with three or more
    edge nodes). Purges reach every region within 2 s. `cache.parent: primary` makes a region's upper tier ask the
    primary region's upper tier before the origin.
36. **Objects and stores.** A bucket belongs to one location (H34), which maps to a region; replication rules are
    H34's and pass decision 30. H44 stores live in the primary region and are reached over the region link;
    release-scoped stores are filled in every region at deploy.
37. **Not offered:** several writable primaries of one database, synchronous replication between regions, automatic
    database failover between regions (H29 keeps "promote by a person"), replicated volumes.

### 3.7 Evacuation and maintenance

38. **`regions.drain { region, mode: traffic | full, compensate: true }`** starts with a check, shown as a plan:
    for every multi-region resource, whether the other regions can take the load (ready instances × H38's soft
    limit against the last hour's peak, and a scheduler preview of the extra instances); every single-region
    resource of the region is listed as a blocker. Data-bearing blockers are never moved by this program.
39. **Steps.** `compensate` (scale the other regions, wait ready) → `traffic` (H40's drain per member: records leave
    DNS, edges forward, requests in flight finish, up to 5 minutes) → with `full`: stop the region's instances,
    keep volumes → state `evacuated`. `relocate: true` moves stateless single-region resources to their fallback
    region first, create before destroy.
40. **`regions.undrain`** starts instances, waits for readiness, returns traffic at 10, 50 and 100 % over 5 minutes
    (H40's `weighted` policy), then lets the other regions scale back. One region operation runs at a time per
    workspace (group `region-ops`, mode `Queue`).
41. **Loss and lifecycle.** When a region is lost, routing moves by itself; extra instances elsewhere start only
    through H38 or `regions.on_loss: compensate` (default `route_only`, so the bill stays traceable).
    `regions.maintenance` is drain → H26 maintenance on its targets → undrain, inside the region's window. A region
    set `disabled` takes no new placements and is listed with the resources that still use it; an installation
    region is removed only 90 days after that notice.

### 3.8 Observability, cost, limits, events

42. **Per region.** Label `region` on H16's request, latency, error, instance and cache series and on log records;
    series `one_region_healthy`, `one_region_failover_total`, `ever_latency_rtt_ms{from,to}`. H24 spans take
    `location = <code>`, so the usage page and the plan preview show cost per region; no new meter. Bytes forwarded
    between regions on Ever-managed capacity are `EgressBytes` at cost (H40 decision 47).
43. **Quotas** (Hobby / Pro / Enterprise): `regions.per_resource` 1 / 3 / 8 (H40's `traffic.pool_members`),
    `regions.workspace_regions` 1 / 10 / 100, `regions.read_regions` 0 / 2 / 5.
44. **Events** (H17 category `regions`; topic `regions:<workspace>`): `region.unhealthy` [critical], `recovered`,
    `control_unreachable` [warning], `draining`, `evacuated`, `restored`, `resource.region_failover`,
    `jurisdiction.refused` [warning], `latency.regressed`. Fields: `id, region, resource_id, state, reason, at`.

### 3.9 Surfaces (constitution IX)

45. **Actions:** `regions.list|get|create|update|disable|delete`, `regions.targets.set`, `regions.defaults.get|set`,
    `regions.routing.get|set`, `regions.health`, `regions.latency`, `regions.recommend`, `regions.resources.status`,
    `regions.drain|undrain|maintenance`, `regions.operations.get|cancel`, `regions.jurisdiction.report|check`; the
    placement itself is edited with `resources.update`. **REST** `/v1/regions[/{code}[/drain|/undrain|/targets]]`,
    `/v1/regions/health`, `/v1/regions/latency`, `/v1/regions/routing`, `/v1/regions/resources/{id}`,
    `/v1/regions/operations/{id}`, `/v1/regions/jurisdiction`. **CLI** `ever-one regions list|create|set|health|
    latency|recommend|drain|undrain|status <resource>|report`. **MCP** tools (`destructiveHint` on drain, disable,
    delete). **Permissions** `regions:read`, `regions:write`, `regions:manage` (drain, routing; installation
    regions need staff).
46. **Console** (`packages/plugins/regions`): a **Regions** page with a map (a bundled world outline, no outside
    tile service) and a list: state, targets, instances, health, the latency matrix, Drain. A **Regions** table on
    the resource page (`resourceTabs`): role (primary, replica, fallback), desired and ready, health, requests,
    p95, cost per hour, which region served the viewer. A region picker in placement, a jurisdiction badge on data
    resources, the drain plan dialog. All of it is hidden while only `default` exists.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/plugins/regions` | T4 | new: regions, memberships, compiled placements, health, latency, operations, jurisdiction log; programs |
| `crates/contracts/regions` | T1 | new: `Regions`, `Jurisdictions`, `RegionHealth`, types |
| `crates/contracts/deploy` | T1 | `Placement.regions`; `PlacementChecks` hook; route fields `writes`, `affinity`, `region_preference`; replay target `region` |
| `crates/contracts/dns` | T1 | `capabilities().routing`, `upsert_routed`, `delete_routed` (default `Unsupported`) |
| `crates/plugins/dns-ever` | T4 | new provider: tables for the responder; `dns-route53` and `dns-fake` gain routed sets |
| `crates/scheduler` | T2 | snapshot `latency`, score `proximity`, filter `jurisdiction` |
| `crates/contracts/node-proto`, `crates/runner-agent` | T1 / T2 | `latency.probe`, `dns.apply`; module `responder`; director region tables |
| `crates/plugins/traffic` (H40) | T4 | region order, memory, `region=` replay, writes split, affinity, preference header |
| `packages/plugins/regions` | — | decision 46 |

## 5. Surfaces

See decisions 45–46.

## 6. Acceptance criteria

- **A-H56-1** With one region (or the plugin off) every earlier test passes and golden edge, DNS and scheduler
  outputs are unchanged.
- **A-H56-2** A target's region follows its nodes' labels, the provider catalogue and H31 locations; a spanning pool
  is refused as a member, naming the two regions.
- **A-H56-3** `placement.regions` compiles to the expected pool set; a region without a target is refused naming it;
  replicas per region and per-region autoscaling hold independently.
- **A-H56-4** Rollout order: `staged` changes the least-busy region first and the primary last with the bake between
  them; a failure in the second region rolls the first back; release commands ran once, in the primary.
- **A-H56-5** Scenario 1 on `dns-fake` in tiers `policy` and `responder` (clients at fixed locations get the nearer
  region); in `plain` both regions are answered.
- **A-H56-6** Scenario 2: records of a stopped region are gone within 10 s and, with TTL 15 s, traffic is served by
  the other region within 30 s; a living edge forwards within 15 s; the last region is never withdrawn.
- **A-H56-7** A region that One cannot reach but a peer can stays published and reads `control_unreachable`
  (control: unreachable from both is withdrawn).
- **A-H56-8** `dns` conformance for routed sets passes on `dns-fake`, `dns-ever` and (live tier) `dns-route53`.
- **A-H56-9** Scenario 3; `region=` to an unhealthy region follows `fallback=`; a fourth hop is refused; a replay to
  the serving region makes no hop.
- **A-H56-10** `Route.writes`: unsafe methods reach the primary, the next `GET` of that client within 5 s too, a
  later one stays local; `Ever-Prefer-Region` is ignored without a valid token in `signed` and honoured in `open`.
- **A-H56-11** Region affinity keeps a client on its first region while healthy and releases it when not.
- **A-H56-12** A bad table pushed to the first region stops the push; the other regions keep their generation.
- **A-H56-13** Latency rows appear within two probe rounds; scenario 6; the same snapshot gives the same placement.
- **A-H56-14** Scenario 5 for every caller of decision 30; `strict` also refuses an instance and a forward outside
  the label; the report lists every copy.
- **A-H56-15** A read replica per region: the read name resolves locally, falls back when the replica lags and
  returns when it has caught up.
- **A-H56-16** A kind with volumes is refused in two regions without `per_region: independent`; a volume move across
  regions shows an estimate and completes over the region link.
- **A-H56-17** A purge reaches both regions within 2 s; with `cache.parent: primary` one origin fetch serves both.
- **A-H56-18** Scenario 7 with zero failed requests; the plan lists single-region blockers; `undrain` ramps 10, 50,
  100 %.
- **A-H56-19** Series and logs carry `region`; spans carry the region as `location`; the plan preview shows cost per
  region.
- **A-H56-20** Every action is reachable from REST, CLI and MCP; events carry only allow-listed fields; the console
  hides region features with one region and passes axe and keyboard checks.

## 8. Not in this spec

Pool sets, forwarding, splits and the replay header itself (H40); the scheduler and internal DNS (H26); provider
region catalogues (H27); replication, failover and promotion of databases (H29); volume copies (H13); bucket
replication (H34); cache contents (H39); tunnels and gateways (H47); compliance mode as a product (H53); anycast, a
provider's global load balancer beyond the seam, replicated volumes and multi-primary data (later).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H56-1 | How a visitor reaches the nearest region without our own network | DNS: `plain`, `policy` or One's own responder; anycast is "Ever cloud only, later". |
| Q-H56-2 | TTL and failover target | TTL 15 s; 30 s through DNS, 15 s at a living edge. |
| Q-H56-3 | Withdrawing a region One cannot reach itself | Only when a peer region agrees or the region reports zero ready instances. |
| Q-H56-4 | Rollout order across regions | Least-busy region first, primary last, one at a time. |
| Q-H56-5 | A client choosing a region by header | Only with a signed token; `open` per route. |
| Q-H56-6 | Moving workloads when latency says so | One recommends and never moves them; `primary: auto` decides once at creation. |
| Q-H56-7 | What jurisdiction labels bind | Data at rest; compute, caches and logs only with `strict`. |
| Q-H56-8 | A pool with nodes in several regions | Allowed as H26 defines it; not eligible for `placement.regions`. |
| Q-H56-9 | Replacements elsewhere for a lost region | Route only; compensation through H38 or an opt-in. |
| Q-H56-10 | Volumes in several regions | Independent volumes by explicit choice; nothing is replicated. |
| Q-H56-11 | The geo database for the responder | Not bundled (Q-H41-7); without data the responder answers all healthy regions. |

## 10. Constitution check

I (one plugin; `dns` with `dns-ever`, `dns-route53` and `dns-fake`; slots, no sibling edges) ✓ · II
(`hickory-server` MIT/Apache-2.0; the world outline is public-domain data) ✓ · III (labels and reports make data
location provable; time-only billing; nothing running is moved or stopped without a plan) ✓ · IV (every state
change through the outbox) ✓ · V (probes and tables per region; A-H56-13) ✓ · VI ✓ · VII (a control for every
refusal; fake and real DNS) ✓ · VIII (one region needs nothing; several regions need only the user's own servers
and DNS) ✓ · IX (decision 45) ✓ · XII (phase C and reserved modes are marked) ✓ · XIII (D-H0) ✓.

## 11. Additions to other specs

| Spec | What is added (additive) |
|---|---|
| H01 | `placement.regions`; `jurisdiction` on data-bearing kinds; route fields `writes`, `affinity`, `region_preference` |
| H03 | hook `PlacementChecks`; targets expose `region`; the plan preview groups by region |
| H04, H27, H31 | `ever.region` is set from the provider region or the location at provisioning; command `latency.probe` |
| H06 | `dns` routed sets; global and per-region names in generated zones; TTL 15 s for them; `dns-route53` policies |
| H09 | per-region overrides of a value; the reserved variables of decision 12; `read_url` resolves per region |
| H10 | region order in the rollout; release commands once in the primary |
| H12 | previews inherit jurisdiction labels and cannot loosen them |
| H13, H15, H29, H34, H44 | call `Jurisdictions::allow` before placing, copying, replicating, backing up or moving data; H29 `read_regions`; H13 cross-region move estimate |
| H16, H17, H24 | label `region`; category `regions`; span `location` = region code; quota keys of decision 43 |
| H26 | scheduler `proximity` and `jurisdiction`; region-aware internal names; pool ranges allocated per region; node-pair latency in facts |
| H38 | policies per region; `autoscale.min_in`; `wake: detour` |
| H39 | upper tier per region; `cache.parent`; purge fan-out across regions |
| H40 | members grouped and ordered by region; `Ever-Replay: region=`; `Ever-Replay-Src` `region=`; region memory; writes split; affinity cookie; preference header; `Ever-Region` |
| H41 | the responder reads `geo`; routing headers are stripped in the `rules` stage |
| H47 | region links are external networks created by One between two of its own gateways |
