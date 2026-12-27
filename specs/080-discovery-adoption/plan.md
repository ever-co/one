# Plan H59: discovery and adoption in place

Spec: [spec.md](spec.md).

## 1. Shape

```text
  a place                    the platform
  ───────                    ────────────
  host files, engine socket
        │  Probe::scan            crates/probes/*            (T2, one crate per family)
        ▼
  items ──Refiner::refine──▶ Inventory::assemble             crates/discovery-scan (T2)
        │  `inventory.scan` over the node link               crates/runner-agent::inventory
        ▼
  DiscoverySource::scan  ◀── Sources slot ◀── discovery-node │ discovery-fake │ kubernetes │ account.*   (T4)
        │  Inventory::validate
        ▼
  discovery plugin: ingest → compare → items, item_events → outbox → console, notifications          (T4)
        │  plan → adopt → adoptions → Resources slot (kind `adopted`)
        ▼
  DiscoverySource::act ──▶ `adopted.<verb>` on the node, checked against the signed alias map
```

Every arrow crosses a contract in `crates/contracts/discovery` (T1). No crate of this spec depends on a plugin, and
no plugin on another.

## 2. Data model (`p_discovery`)

| Table | Columns (types abridged) |
|---|---|
| `scans` | `id scn_…`, `workspace`, `source_kind`, `source_id`, `requested_by` (account or `schedule`), `started_at`, `finished_at`, `status` (`ok`, `partial`, `failed`), `error`, `probes jsonb`, `items int`, `found int`, `changed int`, `gone int`, `first_scan bool`, `truncated bool` |
| `items` | `id dsi_…`, `workspace`, `source_kind`, `source_id`, `key`, `kind`, `name`, `state`, `class`, `product`, `version`, `confidence`, `managed bool`, `attrs jsonb`, `links jsonb`, `notes jsonb`, `fingerprint`, `probe`, `first_seen`, `last_seen`, `missed smallint`, `gone_at`; unique `(workspace, source_kind, source_id, key)` |
| `item_events` | `id bigserial`, `workspace`, `item`, `scan`, `kind` (`found`, `changed`, `gone`, `back`), `changed text[]`, `at` |
| `adoptions` | `id adp_…`, `workspace`, `item` (unique while active), `resource` (H01 id, nullable until the slot is wired), `name`, `project`, `environment`, `verbs text[]`, `adopted_by`, `adopted_at`, `released_at`, `released_by` |

Indexes: `items (workspace, source_kind, source_id, gone_at)`, `items (workspace, kind)`, `item_events (workspace, at desc)`,
`scans (workspace, source_kind, source_id, started_at desc)`. Retention job (daily): scans beyond 30 per source, item
events older than 90 days, items gone for 30 days and never adopted.

## 3. Ingest

One transaction per scan, no network call inside it (a transaction with an id holds back every
durable consumer): the source is scanned first, outside any transaction; then

1. insert the `scans` row;
2. upsert each item by key: `found` when new, `changed` when the fingerprint differs (the changed top-level fact
   names are computed in Rust from the stored and the new `attrs`, plus `state`, `role`, `links`), `back` when
   `gone_at` was set; `last_seen = now()`, `missed = 0`;
3. for stored items of this source that the inventory does not carry: when the probe that reported them ran `ok` in
   this scan, `missed += 1`, and at 2 set `gone_at` and record `gone`; otherwise leave them;
4. append the events to the outbox and the audit row (who scanned);
5. commit.

Batches of 500 items per statement (`UNNEST` arrays), so a 5,000-item inventory is ten round trips.

## 4. Phases

1. **The seam and the node side**: contract, probe crates, runner, agent command, `ever-node inventory`. Proven on
   directory fixtures and on the `node-sandbox` host image.
2. **The plugin on the fixture source**: storage, ingest, comparison, events, read actions and REST, `discovery-fake`.
   Proven on real Postgres with a sequence of fixture inventories.
3. **Nodes as a source**: `discovery-node`, the scan at first link and on a schedule, the "unchanged" short answer.
4. **Adoption**: plan, adopt, release, the `adopted` resource kind, the alias map and `adopted.*` verbs on the agent,
   audit with provenance.
5. **Surfaces**: console plugin, CLI, MCP tools, docs page `docs/platform/discovery.md`.
6. **Clusters**: the `kubernetes` plugin's source and kinds.
7. **Follow-ups**: notifications catalogue, engine-event trigger, exposure verdicts with H30.

Phase 1 needs nothing but H04 phase 1. Phase 3 needs the node link and uses H04's later phases only for the
static-binary packaging. Phase 4's alias signing needs H04 phase 3 (identity and safety); without it the alias map is
sent in the session of an authenticated link. Phase 6 needs H07 phase 2.

## 5. Tests

- Contract: unit tests (bounds, fingerprints, redaction with controls).
- Probes: pure parsers on text; directory fixtures per probe; one fixture host for the whole standard scan
  (`crates/discovery-scan/tests/fixtures/host-a`), asserted as a map: sites → listeners → owners, roles, notes.
- Agent: `inventory.scan` through `link::Runtime` with a scripted scanner; `unsupported` on an agent built without it.
- Plugin: `crates/integration-tests` on real Postgres: a sequence of fixture inventories gives the expected events;
  tenancy 404s; first-scan silence; the skipped-probe control; limits (413).
- Sandbox (`tools/node-sandbox`): the before/after inventory of scenario 1 and 2 (files, container ids, unit start
  times), the refused verb on a non-adopted object.

## 6. Additions to other specs

| Spec | Addition |
|---|---|
| H04 | `inventory.scan` is owned by H59; agent policy keys `discovery.enabled`, `discovery.period_s`; the static binary is the default install on a person's own server (Q-H59-6); the reserved prefix `adopted.` (H59) |
| H05 | decision 4 gains the second exception: `adopted.*` acts on objects in the signed alias map only |
| H07 | the plugin registers a `kubernetes` discovery source and the kinds `k8s.workload`, `k8s.release`, `k8s.route`, `k8s.job`, `k8s.claim` |
| H16, H17 | the `discovery.*` events in the timeline and the notification catalogue |
| H25 | connect → found → adopt is the first-run path; the Found page and the map |
| H27 | account-level listings are discovery sources (`account.<provider>`, H60) |
| H37 | decision 23's host scan reads H59's inventory; conversion starts from an adopted resource |
| H48 | decision 50 is replaced by H59 (adoption without a restart) |
| H52 | provenance fields reach `adopted.*` audit lines; the operator reads `discovery.items` and notes |
