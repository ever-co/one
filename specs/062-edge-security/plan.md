# Plan H41: edge security

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model

```sql
-- p_waf
CREATE TABLE p_waf.rulesets (                            -- wrs_…; the last 50 per scope and kind are kept
  id TEXT PRIMARY KEY, workspace_id TEXT, scope_kind TEXT NOT NULL CHECK (scope_kind IN
    ('installation','workspace','project','environment','resource')), scope_id TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('rules','managed','bots')), version INT NOT NULL,
  body JSONB NOT NULL, hash TEXT NOT NULL, note TEXT, cost_us INT, warnings JSONB NOT NULL DEFAULT '[]',
  created_by TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), UNIQUE (scope_kind, scope_id, kind, version)
);
CREATE TABLE p_waf.pointers (
  scope_kind TEXT NOT NULL, scope_id TEXT NOT NULL, kind TEXT NOT NULL, workspace_id TEXT,
  active_version INT, draft JSONB, shadow_version INT,
  rollout JSONB,                                         -- { to_version, step, share_bp, seed, program_id, started_at }
  updated_by TEXT, updated_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (scope_kind, scope_id, kind)
);
CREATE TABLE p_waf.lists (                               -- wls_…
  id TEXT PRIMARY KEY, workspace_id TEXT, scope_kind TEXT NOT NULL, scope_id TEXT NOT NULL, name TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('network','country','asn','string')), entries JSONB NOT NULL, source_url TEXT,
  refreshed_at TIMESTAMPTZ, hash TEXT NOT NULL, updated_by TEXT, updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (scope_kind, scope_id, name)
);
CREATE TABLE p_waf.bundles (                             -- wbn_…: baseline, bot directory, proxy range lists
  id TEXT PRIMARY KEY, name TEXT NOT NULL, version TEXT NOT NULL, kind TEXT NOT NULL CHECK (kind IN
    ('rules','bots','proxy-ranges')), body JSONB NOT NULL, signature TEXT NOT NULL, source TEXT NOT NULL,   -- release | channel | import | workspace
  workspace_id TEXT, received_at TIMESTAMPTZ NOT NULL DEFAULT now(), UNIQUE (name, version, workspace_id)
);
CREATE TABLE p_waf.attack_modes (
  scope_kind TEXT NOT NULL, scope_id TEXT NOT NULL, workspace_id TEXT NOT NULL, level TEXT NOT NULL,
  cause TEXT NOT NULL CHECK (cause IN ('manual','auto')), detail JSONB, until TIMESTAMPTZ, set_by TEXT,
  set_at TIMESTAMPTZ NOT NULL DEFAULT now(), auto JSONB, PRIMARY KEY (scope_kind, scope_id)
);
CREATE TABLE p_waf.posture (                             -- floors, trusted proxies, origin lock, on_director_down
  scope_kind TEXT NOT NULL, scope_id TEXT NOT NULL, settings JSONB NOT NULL, updated_by TEXT,
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (scope_kind, scope_id)
);
CREATE TABLE p_waf.node_status (                         -- what each edge node runs; written from `waf.status` frames
  node_id TEXT PRIMARY KEY, table_hash TEXT, versions JSONB NOT NULL DEFAULT '{}', geo_version TEXT,
  lagging_since TIMESTAMPTZ, reported_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE p_waf.geo_sources (
  id TEXT PRIMARY KEY, provider TEXT NOT NULL, licence TEXT NOT NULL, attribution TEXT, storage_key TEXT NOT NULL,
  checksum TEXT NOT NULL, built_at TIMESTAMPTZ NOT NULL, active BOOLEAN NOT NULL DEFAULT false
);
CREATE TABLE p_waf.rule_minutes (                        -- per-rule aggregates for analytics; kept as events are
  workspace_id TEXT NOT NULL, resource_id TEXT NOT NULL, rule_id TEXT NOT NULL, minute TIMESTAMPTZ NOT NULL,
  action TEXT NOT NULL, mode TEXT NOT NULL, matches BIGINT NOT NULL, top JSONB,   -- paths, countries, networks, clients
  PRIMARY KEY (resource_id, rule_id, minute, action, mode)
) PARTITION BY RANGE (minute);
-- p_protection
CREATE TABLE p_protection.policies (                     -- ppl_…; versions kept like rule sets
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, environment_id TEXT NOT NULL, resource_id TEXT, ref_key TEXT NOT NULL DEFAULT '',
  version INT NOT NULL, active BOOLEAN NOT NULL, body JSONB NOT NULL, password_hash TEXT, origin TEXT NOT NULL DEFAULT 'user',  -- user | default | previews
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX policies_active ON p_protection.policies (environment_id, coalesce(resource_id,''), ref_key) WHERE active;
CREATE TABLE p_protection.tokens (                       -- pbt_… and psl_…; the token text is never stored
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('bypass','bypass-short','share')),
  environment_id TEXT NOT NULL, resource_id TEXT, path_prefix TEXT, skips TEXT[] NOT NULL DEFAULT '{}', networks JSONB,
  key_id TEXT NOT NULL, label TEXT, max_visitors INT, created_by TEXT NOT NULL, minted_with TEXT,
  expires_at TIMESTAMPTZ NOT NULL, revoked_at TIMESTAMPTZ, created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE p_protection.keys (id TEXT PRIMARY KEY, environment_id TEXT NOT NULL, public_key BYTEA NOT NULL,
  private_sealed TEXT NOT NULL, state TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now());
```

Security events are not a table of this spec: they are `p_logs.lines` rows with source `security` (H16), in the
retention class of the workspace's plan. Challenge keys (HMAC, per installation scope, rotated daily, the previous one
valid) and email codes (hashed, 10 minutes) live in `p_waf.posture` and a small `p_protection.codes` table.

## 2. Contracts

- **`edge::rules`** (types only; serde with `deny_unknown_fields`; schema `ever-rules/1` generated from them): `Rule`,
  `Expr`, `Cond { field: Field, op: Op, value }`, `Action`, `RuleSet { version, rules, require_geo }`, `ManagedPin {
  bundle, version | Latest, overrides, exclude }`, `BotPolicy`, `AttackMode`, `ProtectionTable { policies, keys,
  revoked, password_hashes }`, `PostureState { floors, trusted_proxies, system_bypass, origin_lock }`, `RulesTable {
  scopes: Vec<ScopeRules>, lists, bundles, bots, attack, challenge_keys, geo_version, rollout }` (the value under
  stage id `rules` in H40's `DirectorTable`; `ProtectionTable` under `access`), `SecurityEvent`, `Tri { True, False,
  Unknown }`. `EdgeProvider::tls_fingerprint() -> TlsFingerprint` (default `None`); capability keys `waf`,
  `protection`. Conformance R1–R26 (§6).
- **`geo`** (T1): `GeoReader`, `GeoInfo`, `GeoMetadata { provider, licence, attribution, built_at, has_region, has_asn
  }`, registry `GeoReaders`, `conformance::run(reader, fixtures)` (known addresses, IPv4 and IPv6, a miss, metadata
  honesty).
- **`deploy::workload`**: `Route.webhooks: Vec<WebhookCheck { path, scheme, secret_ref, header, tolerance_seconds }>`,
  `Route.inspect_body: bool` (both skipped when default, so hashes hold). `Workload::problems`: a webhook path must be
  inside the route.
- **`deploy`** slot `ProtectionPolicies` over `{ set_for_preview(&mut PgConnection, PreviewPolicy { environment,
  ref_key, access, forced }) ; effective(resource) -> Option<PolicySummary> }` (empty slot: `None`; H12 then keeps
  writing route `auth`).
- **`node-proto`** (advertised in `hello` as `rules`, `access`, `geo`, `kernel_floors`): the two stage tables ride
  H40's `director.apply`; `geo.apply { version, url, checksum }` (the node pulls the file from One); H30's
  `firewall.apply` gains `floors { … }`, `ban_set`, `origin_lock { ranges }`; command `guard.ban_local` (director →
  agent → nft set); frames `waf.status { table_hash, versions, geo_version }` and `security` log batches.
- **Fakes:** `geo-fake` (a scripted map); `edge-fake` runs `crates/edge-rules` in memory with a fake clock, a fake
  peer for counter sync and a scripted resolver; `dns-fake` gains reverse records; `mail`'s capture transport serves
  email codes.

## 3. Programs and consumers (H02)

| Name | Kind | Steps |
|---|---|---|
| `waf.publish` | program per (scope, kind); group `waf-publish`, `Queue`; semaphores `abort`, `cancel` | `validate` (schema, limits, cost benchmark, geo and fingerprint warnings) → `version` (row + pointer in one transaction; `rollout: all` ends here) → per step `share` (rollout share in the table, `director.apply`, wait acks) → `bake` (compare would-refuse on previously-`2xx` paths every 15 s) → next; `finish` (active pointer) or `revert` |
| `waf.compile` | consumer of pointer, list, bundle, attack-mode, posture and resource events | build the `RulesTable` of every affected target → `EdgeParts` → `director.apply` |
| `waf.bundles.sync` | schedule daily; also at boot | read bundles of the running release and of the channel (`crates/outbound`), verify signatures, store; start `waf.bundle_adopt` per following scope |
| `waf.bundle_adopt` | program per (scope, bundle) | `shadow` 24 h → compare → activate, or wait with `waf.bundle_update_held` |
| `waf.ranges.refresh` | schedule daily | fetch published address ranges of directory entries and proxy lists → new `bots` / `proxy-ranges` bundle versions when changed |
| `waf.geo.build` | schedule weekly, when enabled | download the public-domain sets → build the range file → store → `geo.apply` to edge nodes |
| `waf.attack_expire`, `waf.lists.refresh`, `waf.prune` | schedules | end timed attack modes; refresh URL lists hourly; drop `rule_minutes` partitions and old versions |
| `waf.status` sink | frame consumer | upsert `node_status`; raise or resolve `waf.node_lagging`; record node-local automatic attack modes and fan them out |
| `protection.compile` | consumer of policy, token, key and preview events | build `ProtectionTable` per target → `director.apply` |
| `protection.rotate_keys`, `protection.expire` | schedules | key rotation every 90 days; `protection.token_expiring` at 14, 7 and 1 days; purge expired tokens after 30 days |

Publishing a protection policy and a bot policy uses the same `waf.publish` code path (`kind`), without the staged
steps unless asked.

## 4. Edge and runtime

- **`crates/edge-rules`** — `compile(RulesTable) -> Compiled` (per scope: an address trie per list and per `cidr`
  condition, one `aho-corasick` automaton for `contains`, one `regex::RegexSet`, field accessors resolved to indexes;
  rules reordered only inside provably independent groups); `evaluate(&Compiled, &RequestFacts) -> Outcome` is pure
  and allocation-free on the pass path. `RequestFacts` is filled once per request (decoded path, lower-cased header
  view, geo lookup, bot class). Phases run as `spec` decision 11 lists them.
- **Counters:** a sharded map `key → window state`; sync is a UDP exchange on the mesh address (port 7420) of `{ rule,
  key hash, window, count }` deltas every second, authenticated by a per-pool key from the table; the snapshot goes to
  `/var/lib/ever-one/director/counters.bin` every 5 s.
- **Bot classifier:** directory patterns → claimed identity → proof (reverse lookup through the node resolver with a
  300 ms budget and a result cache of 100,000 addresses; range tries; RFC 9421 verification with keys from the
  bundle).
- **Challenge:** the page is one embedded HTML file (≤ 20 KiB, localised strings from the table); `POST
  /_ever/challenge/verify` checks the proof (nonce bound to the client network and a 2-minute window) and sets the
  clearance cookie. Difficulty rises with the scope's challenge rate.
- **`access` stage:** protection (cookie `__ever_access`, tokens, share links, password page `/_ever/access`, Argon2id
  verification on a blocking pool with a limit of 4 concurrent checks) then the route's `ip_allow` and `auth` (basic
  from leased user files; `platform` and `oidc` through the agent's forward-auth cache, H06 decision 4a, unchanged).
- **Anomaly detector:** per resource an hour-of-week baseline (exponentially weighted) in
  `/var/lib/ever-one/director/baseline.json`; evaluated every 10 s.
- **Agent:** `firewall` renders the floors, `ever_ban` and origin lock into table `inet ever` (H30's renderer);
  `guard` accepts `ban_local`; `geo` fetches and swaps the file; security events join the log batcher with their own
  rate cap.
- **`edge-caddy`:** when the stage is advertised the compiler omits `ip_allow`, `rate_limit` and auth handlers and
  marks the route for the director; the public servers get the connection, stream and timeout settings of spec
  decision 28 and, where configured, the PROXY-protocol listener wrapper and client-certificate policy for trusted
  proxies. Option names are confirmed against the pinned provider version at build time.
- **Kubernetes:** nothing new to render beyond H40's cluster director; its replicas sync counters through a headless
  Service; NetworkPolicy admits that port between director pods only.

## 5. Frontend

`packages/plugins/waf`: project and workspace route `firewall` with tabs `Overview` (`TrafficView` on kit `TimeChart`,
`AttackSwitch`), `Rules` (`RuleList` with inherited groups, `RuleEditor` form and JSON modes, `DiffView`,
`PublishDialog`, `HistoryList`, `TemplateGallery`, `RuleTester`), `Managed`, `Bots` (`CategoryMatrix`), `Events`
(`EventSearch`, `EventDrawer`), `Settings` (`PostureForm`, `TrustedProxies`, `GeoCard`).
`packages/plugins/protection`: `ProtectionCard` in environment settings, `TokenList`, `ShareDialog`, a badge on
preview and release-URL rows, and the "why was this refused" lookup on the Networking tab. Both live on their topics.

## 6. Tests

- **Unit:** evaluator against a reference interpreter (`proptest`), three-valued logic, the cost benchmark, each
  algorithm of the counters on a fake clock, the sync bound, bot proofs, the proof-of-work verifier, token and cookie
  codecs, webhook signature schemes on published vectors, the policy composition matrix.
- **Integration (real Postgres;** `edge-fake`, `geo-fake`, `dns-fake`, `mail` capture, `workload-fake`): spec
  scenarios 1–7; crash injection in `waf.publish` and `waf.bundle_adopt`; propagation with 20 fake nodes; quotas;
  audit rows; the H06 differential suite (A-H41-1).
- **Conformance:** the `edge` suite adds R1 fields, R2 operators, R3 actions, R4 phase order, R5 scope order, R6 log
  and shadow, R7 staged share, R8–R10 rate algorithms, sync and fail-safe, R11 persistent block, R12 baseline sample,
  R13 bot classes, R14 challenge flow, R15 clearance binding, R16 attack mode and its passes, R17 webhook signatures,
  R18 floors, R19 trusted proxy sources, R20 origin lock, R21–R23 protection methods, tokens and share links, R24
  composition with route `auth`, R25 event shape and flood cap, R26 unknown fields; run on `edge-fake` and on
  `edge-caddy` in `node-sandbox`. The `geo` kit runs per provider.
- **End to end:** `node-sandbox` (one node; three nodes for counters and propagation), `kube-sandbox` with the cluster
  director; console (write a rule → log → enforce → event → roll back; protect an environment → token → share link;
  axe and keyboard).
- **Load:** `ever-one loadtest waf`: 2,000 requests/s with 200 rules (≤ 100 µs p99 in the stage), a flood of 10,000
  refused requests/s for 5 minutes (node stays responsive, event cap holds), nightly.

## 7. Phases

1. Contracts, schema, both plugin skeletons, the evaluator and compiler on the fake (A-H41-1, 2, 3, 4).
2. Rule sets: drafts, validate, publish, log and shadow, staged rollout, rollback, propagation (A-H41-5, 6, 7).
3. Rate limits and counter sync; persistent blocks; the node seam and floors (A-H41-8, 13, 14).
4. Protection: policies, methods, tokens, share links, composition with H06 and H12 (A-H41-16, 17, 18).
5. Geo contract and providers; trusted proxies and origin lock (A-H41-15, 19).
6. Managed bundles and the baseline (A-H41-9).
7. Bots, the challenge, attack mode with webhook checks and automatic triggers (A-H41-10, 11, 12).
8. Events, analytics, alerts; surfaces and console; Kubernetes; docs `docs/platform/firewall.md` and
   `docs/platform/protection.md` (A-H41-20, 21, 22).
9. Phase B: the invisible check.
