# Plan H56: regions and global placement

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model

```sql
-- p_regions
CREATE TABLE p_regions.regions (                          -- rgn_…
  id TEXT PRIMARY KEY, workspace_id TEXT, code TEXT NOT NULL, name TEXT NOT NULL,   -- workspace_id NULL = installation
  country TEXT, lat REAL, lon REAL, jurisdictions TEXT[] NOT NULL DEFAULT '{}',
  state TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active','draining','evacuated','disabled')),
  maintenance JSONB, builtin BOOLEAN NOT NULL DEFAULT false, disabled_at TIMESTAMPTZ,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX regions_code ON p_regions.regions (COALESCE(workspace_id, ''), code);
CREATE TABLE p_regions.memberships (
  target_id TEXT PRIMARY KEY, workspace_id TEXT, region_id TEXT NOT NULL REFERENCES p_regions.regions(id),
  source TEXT NOT NULL CHECK (source IN ('label','provider','location','manual')), spanning TEXT[],
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE p_regions.defaults (environment_id TEXT NOT NULL, region_id TEXT NOT NULL, target_id TEXT NOT NULL,
  PRIMARY KEY (environment_id, region_id));
CREATE TABLE p_regions.resource_regions (                 -- the compiled placement, one row per region
  resource_id TEXT NOT NULL, ref_key TEXT NOT NULL DEFAULT '', workspace_id TEXT NOT NULL, region_id TEXT NOT NULL,
  target_id TEXT NOT NULL, role TEXT NOT NULL CHECK (role IN ('primary','replica','fallback')), position INT NOT NULL,
  replicas JSONB, state TEXT NOT NULL DEFAULT 'pending',  -- pending|live|draining|drained|asleep
  health TEXT NOT NULL DEFAULT 'unknown', health_since TIMESTAMPTZ, ready INT NOT NULL DEFAULT 0,
  PRIMARY KEY (resource_id, ref_key, region_id)
);
CREATE TABLE p_regions.health (                           -- region-level, per workspace or installation
  region_id TEXT NOT NULL, observer TEXT NOT NULL,        -- 'one' or a peer region id
  ok BOOLEAN NOT NULL, failures INT NOT NULL DEFAULT 0, checked_at TIMESTAMPTZ NOT NULL, PRIMARY KEY (region_id, observer)
);
CREATE TABLE p_regions.latency (
  from_target TEXT NOT NULL, to_kind TEXT NOT NULL CHECK (to_kind IN ('target','node','endpoint')), to_id TEXT NOT NULL,
  workspace_id TEXT, rtt_ms REAL NOT NULL, p95_ms REAL, samples INT NOT NULL, measured_at TIMESTAMPTZ NOT NULL,
  PRIMARY KEY (from_target, to_kind, to_id)
);
CREATE TABLE p_regions.latency_hourly (from_target TEXT, to_kind TEXT, to_id TEXT, hour TIMESTAMPTZ, rtt_ms REAL,
  PRIMARY KEY (from_target, to_kind, to_id, hour));        -- kept 7 days
CREATE TABLE p_regions.routing (                          -- per zone
  zone TEXT PRIMARY KEY, workspace_id TEXT, tier TEXT NOT NULL CHECK (tier IN ('plain','policy','responder','external')),
  provider_connection TEXT, ttl_seconds INT NOT NULL DEFAULT 15, generation BIGINT NOT NULL DEFAULT 1
);
CREATE TABLE p_regions.names (                            -- global and per-region names and what was last published
  name TEXT PRIMARY KEY, resource_id TEXT NOT NULL, region_id TEXT, zone TEXT NOT NULL, published JSONB, published_at TIMESTAMPTZ
);
CREATE TABLE p_regions.operations (                       -- rgo_…
  id TEXT PRIMARY KEY, workspace_id TEXT, region_id TEXT NOT NULL, kind TEXT NOT NULL,   -- drain|undrain|maintenance
  mode TEXT, plan JSONB NOT NULL, state TEXT NOT NULL, program_id TEXT, started_by TEXT,
  started_at TIMESTAMPTZ NOT NULL DEFAULT now(), ended_at TIMESTAMPTZ
);
CREATE TABLE p_regions.jurisdiction_log (                 -- refusals and grants of labelled data; kept 400 days
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, resource_id TEXT NOT NULL, caller TEXT NOT NULL, region_id TEXT NOT NULL,
  labels TEXT[] NOT NULL, allowed BOOLEAN NOT NULL, at TIMESTAMPTZ NOT NULL DEFAULT now()
);
```

The region catalogue (`regions.catalog.json`: provider, provider region code, our code, place, coordinates, labels)
ships with the release and seeds built-in rows on first use. `jurisdiction` itself is a field of the resource spec
(H01), not a table here.

## 2. Contracts

- **`regions`** (T1): `Regions { of_target(target) -> RegionRef, get(code, scope), list(scope), order_from(region,
  candidates) -> Vec<RegionRef> }`, `RegionHealth { for_resource(resource) -> Vec<RegionState> }`, `Jurisdictions {
  allow(&mut PgConnection, resource, region, caller) -> Result<(), JurisdictionRefusal { label, region }>,
  labels_of(resource) }`. With no provider registered, `of_target` returns `default` and `allow` returns `Ok`.
- **`deploy`** (additive): `Placement.regions: Option<RegionPlacement { primary: RegionChoice, members: BTreeMap<Code,
  RegionMember { replicas, target }>, fallback: Vec<Code>, order: Staged | PrimaryFirst | Parallel }>`;
  `PlacementChecks` (a plugin adds a check to H03's validation; the result names the rule); `Route.writes`,
  `Route.affinity`, `Route.region_preference`; `ReplayTarget::Region`. Canonical JSON omits absent fields, so
  existing hashes hold.
- **`dns`** (additive): `DnsCapabilities.routing: Vec<RoutingKind { Geo, Latency, Weighted, Health }>`,
  `upsert_routed(cx, RoutedRecord)`, `delete_routed`, `list_routed`; conformance scenarios for routed sets (create,
  flip health, remove one set, last set kept). `dns-fake` resolves a routed name for a given client location.
- **`scheduler`**: `Snapshot.latency: BTreeMap<(NodeId, NodeId), u32>`, `Request.near: Vec<NodeId>`,
  `Request.allowed_regions: Option<BTreeSet<Code>>`; score `proximity`, filter `jurisdiction`; both appear in the
  stored explanation (H26 decision 11).
- **`node-proto`** (advertised in `hello`): `latency.probe { round, targets[{ id, address, port }] }` → result `{
  id, rtt_ms[], failed }`; `dns.apply { generation, zones[{ name, records[], routed[] }], regions[] }` for
  responder nodes; `director.apply` tables gain `regions { order[], health{}, primary, affinity_key }`.

## 3. Programs and consumers (H02)

| Name | Kind | Steps |
|---|---|---|
| `regions.membership` | consumer of server label, pool and target events | recompute a target's region; flag `spanning` |
| `regions.compile` | consumer of resource placement changes | validate (targets, jurisdiction, quotas) → write `resource_regions` → set the pool set through `resources` → signal `regions.publish` |
| `regions.rollout_order` | hook called by H10's pipeline (slot `RolloutOrder`) | returns member waves for `staged`, `primary_first`, `parallel` |
| `regions.health` | schedule every 5 s per region (leased) | One's probe + peer reports (`peer.health` frames of H40) → `health` rows → state change with the witness rule |
| `regions.publish` | reconcile per zone (coalesced 1 s) | build record sets from healthy regions → provider `upsert_routed` or `dns.apply` → verify by lookup |
| `regions.tables` | reconcile per region | director region tables pushed region by region; stop on a rejected generation |
| `regions.latency` | schedule every 5 min | pick probe nodes → `latency.probe` → smooth → `latency`, hourly rollup; `latency.regressed` at 2× for 3 rounds |
| `regions.drain` | program per operation (group `region-ops`, `Queue`) | `check` (plan) → `compensate` → `traffic` → `stop` (full) → `evacuated`; semaphores `confirm`, `cancel` |
| `regions.undrain` | program per operation | start → ready → ramp 10/50/100 % → `active` |
| `regions.maintenance` | program | drain → `pools.maintenance` per target (child) → undrain; H02 window gate |
| `regions.report` | action-started job | walk labelled resources and their copies through owners' slots → NDJSON |

## 4. Edge, agent and scheduler

- **Director** (H40's crate): the `pool` stage orders members by the region table (local first, then `fallback[]`,
  then latency), keeps a 10 s failure memory per (resource, region), handles `region=` replay targets, the writes
  split and its cookie, the affinity cookie, the preference header check and the `Ever-Region` response header.
- **Responder** (`dns-ever`): agent module `responder` on edge nodes labelled `ever.dns=true`: `hickory-server`
  with an in-memory authority fed by `dns.apply`; client subnet or resolver address → `geo` → ordered regions; UDP
  and TCP 53; per-source response rate limit; answers from its last table when One is unreachable.
- **Probes**: agent module `latency` (TCP connect timing, five samples, 2 s timeout); results ride the link.
- **Scheduler**: `pools.schedule` fills `Snapshot.latency` from `p_regions.latency` through slot `Regions`.

## 5. Frontend (`packages/plugins/regions`)

Regions page (live on `regions:<workspace>`): SVG map from the bundled outline with one marker per region (state
colour, instance count), the list, the latency matrix (kit `DataTable` heat cells), create and edit forms with the
catalogue as suggestions, the drain plan dialog with blockers. Resource page tab **Regions** (decision 46), the
placement region picker with cost per region from H24's estimate, jurisdiction badge and refusal messages.

## 6. Tests

Unit: placement compilation, rollout waves, witness rule truth table, nearest-region ordering (distance and
latency), scheduler `proximity` property tests (pure, reproducible), jurisdiction matching, header parsing.
Integration on real Postgres with `dns-fake`, `edge-fake`, `geo-fake` and the H13/H15/H29/H34 fakes: every scenario
of spec §2; **the two-region failover test** (fake clock for TTL, scripted probe failures, timeline asserted ≤ 30
s); crash injection in `regions.drain` and `regions.publish`; the refusal matrix of decision 30. Conformance: `dns`
routed sets on `dns-fake` and `dns-ever` (sandbox responder queried over UDP and TCP). E2E on two `node-sandbox`
pools: scenarios 1–3 and 7 under load. **Live tier** (skipped without credentials): `dns-route53` in a sandbox
hosted zone — routed sets created, health flipped, cleaned up.

## 7. Phases

- **A:** regions and membership, `placement.regions` → pool set, rollout order, tiers `plain` and
  `policy`, health and failover, `region=` replay, `Ever-Region` (A-H56-1–9, 12).
- **B:** `dns-ever`, latency probes and `proximity`, jurisdiction, read replicas and region-aware names over region
  links, drain and undrain, the console map (A-H56-5 `responder`, 13–16, 18).
- **C:** writes split, affinity, preference header, `cache.parent`, `provider-lb` seam (A-H56-10, 11, 17).
