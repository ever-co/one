# Plan H54: observability for apps

Spec: [spec.md](spec.md). Constitution check: spec §10. Decision numbers below are the spec's.

## 1. Data model

Telemetry tables (`p_traces.*`, `p_errors.*`) live in the observe database when `ONE_OBSERVE_DATABASE_URL` is set
(H16 decision 18), else in the main one. Everything else is in the main database.

```sql
-- p_drains
CREATE TABLE p_drains.drains (
  id TEXT PRIMARY KEY,                       -- drn_…
  workspace_id TEXT NOT NULL, name TEXT NOT NULL,
  scope TEXT NOT NULL CHECK (scope IN ('workspace','project','environment','resource')), scope_id TEXT NOT NULL,
  signals TEXT[] NOT NULL, sink_kind TEXT NOT NULL, config JSONB NOT NULL, sealed BYTEA,   -- AAD drain:<id>
  filters JSONB NOT NULL DEFAULT '{}', sampling JSONB NOT NULL DEFAULT '{}',
  mode TEXT NOT NULL DEFAULT 'durable', include_previews BOOLEAN NOT NULL DEFAULT false,
  route TEXT NOT NULL DEFAULT 'control', enabled BOOLEAN NOT NULL DEFAULT true,
  state TEXT NOT NULL DEFAULT 'healthy', state_since TIMESTAMPTZ, last_error JSONB,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), UNIQUE (workspace_id, name)
);
CREATE TABLE p_drains.overrides (              -- decision 4
  drain_id TEXT REFERENCES p_drains.drains(id) ON DELETE CASCADE, scope TEXT NOT NULL, scope_id TEXT NOT NULL,
  action TEXT NOT NULL CHECK (action IN ('off','sample')), sampling JSONB, PRIMARY KEY (drain_id, scope, scope_id)
);
CREATE TABLE p_drains.legs (drain_id TEXT NOT NULL, family TEXT NOT NULL, cursor TEXT, lag_seconds INT,
  sent BIGINT NOT NULL DEFAULT 0, failing_since TIMESTAMPTZ, PRIMARY KEY (drain_id, family)); -- the events families
CREATE TABLE p_drains.loss (id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, drain_id TEXT NOT NULL,
  signal TEXT NOT NULL, from_ts TIMESTAMPTZ NOT NULL, to_ts TIMESTAMPTZ NOT NULL, records BIGINT NOT NULL,
  reason TEXT NOT NULL, reported BOOLEAN NOT NULL DEFAULT false);  -- decision 8; written through drain-delivery

-- H16's tables, additive (owned by this spec's phases 1 and 2)
ALTER TABLE p_logs.drains     ADD COLUMN IF NOT EXISTS drain_id TEXT;      -- leg of a p_drains row, or NULL
ALTER TABLE p_observe.exports ADD COLUMN IF NOT EXISTS drain_id TEXT;
ALTER TABLE p_logs.lines      ADD COLUMN IF NOT EXISTS trace_id BYTEA, ADD COLUMN IF NOT EXISTS span_id BYTEA;
CREATE TABLE p_logs.stream_groups (            -- decision 14
  workspace_id TEXT NOT NULL, name TEXT NOT NULL, selector JSONB NOT NULL, cursor TEXT,
  member TEXT, lease_until TIMESTAMPTZ, PRIMARY KEY (workspace_id, name)
);

-- p_traces
CREATE TABLE p_traces.settings (scope TEXT, scope_id TEXT, settings JSONB NOT NULL, PRIMARY KEY (scope, scope_id));
CREATE TABLE p_traces.ingest_tokens (environment_id TEXT PRIMARY KEY, token_hash BYTEA NOT NULL, rotated_at TIMESTAMPTZ);
CREATE TABLE p_traces.spans (                  -- pg store; RANGE by day; dropped by traces.prune
  workspace_id TEXT NOT NULL, trace_id BYTEA NOT NULL, span_id BYTEA NOT NULL, parent_id BYTEA,
  resource_id TEXT, process_key TEXT, release_id TEXT, environment_id TEXT, component TEXT NOT NULL, -- edge|app|function
  name TEXT NOT NULL, kind SMALLINT NOT NULL, status SMALLINT NOT NULL, start_ts TIMESTAMPTZ NOT NULL,
  duration_us BIGINT NOT NULL, attributes JSONB, events JSONB, links JSONB, partial BOOLEAN NOT NULL DEFAULT false
) PARTITION BY RANGE (start_ts);
-- per partition: (workspace_id, trace_id); (workspace_id, resource_id, start_ts DESC);
--   partial indexes WHERE status = 2 and WHERE duration_us >= 1000000
CREATE TABLE p_traces.usage_daily (workspace_id TEXT, day DATE, spans BIGINT, rate_factor REAL, PRIMARY KEY (workspace_id, day));
CREATE TABLE p_traces.legs (drain_id TEXT PRIMARY KEY, cursor TEXT, lag_seconds INT, failing_since TIMESTAMPTZ);
CREATE TABLE p_traces.profiles (id TEXT PRIMARY KEY, workspace_id TEXT, resource_id TEXT, release_id TEXT, type TEXT,
  start_ts TIMESTAMPTZ, seconds INT, labels JSONB, object_key TEXT NOT NULL, bytes BIGINT);

-- p_errors
CREATE TABLE p_errors.issues (
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT NOT NULL,
  resource_id TEXT NOT NULL, fingerprint BYTEA NOT NULL, title TEXT NOT NULL, culprit TEXT, runtime TEXT,
  first_seen TIMESTAMPTZ NOT NULL, last_seen TIMESTAMPTZ NOT NULL, first_release TEXT, last_release TEXT,
  status TEXT NOT NULL DEFAULT 'open', resolved_in TEXT, ignore_until JSONB, assignee TEXT, merged_into TEXT,
  total BIGINT NOT NULL DEFAULT 0, UNIQUE (resource_id, fingerprint)
);
CREATE TABLE p_errors.counts (issue_id TEXT, hour TIMESTAMPTZ, release_id TEXT, n INT, PRIMARY KEY (issue_id, hour, release_id));
CREATE TABLE p_errors.samples (issue_id TEXT, seen_at TIMESTAMPTZ, release_id TEXT, trace_id BYTEA, detail JSONB); -- ≤ 10 per issue

-- p_webanalytics (settings only; points live in the environment's dataset `web`)
CREATE TABLE p_webanalytics.sites (project_id TEXT, environment_id TEXT, settings JSONB NOT NULL,
  dataset_resource_id TEXT, PRIMARY KEY (project_id, environment_id));
CREATE TABLE p_webanalytics.salts (day DATE PRIMARY KEY, sealed BYTEA NOT NULL);       -- deleted after 48 h
-- also: reports (id, project_id, name, query, created_by); vitals_state (resource_id, release_id, metric, p75, samples)

-- p_databrowser (credential_ref names H14's ephemeral credential; the secret is never stored here)
CREATE TABLE p_databrowser.sessions (id TEXT PRIMARY KEY, workspace_id TEXT, resource_id TEXT, account_id TEXT,
  principal_kind TEXT, mode TEXT NOT NULL DEFAULT 'read', credential_ref TEXT, opened_at TIMESTAMPTZ,
  last_used_at TIMESTAMPTZ, closed_at TIMESTAMPTZ);
-- also: saved_queries (id, project_id, resource_id, name, statement, params, shared, description, created_by);
--   history (account_id, resource_id, fingerprint, statement_hash, ran_at, rows, ms); settings (workspace_id, settings)

-- p_buildinfo
CREATE TABLE p_buildinfo.records (id TEXT PRIMARY KEY, workspace_id TEXT, resource_id TEXT, deployment_id TEXT UNIQUE,
  build_id TEXT, fingerprint TEXT, parts JSONB, plan JSONB, files JSONB, inputs JSONB, steps JSONB, object_key TEXT);

-- p_costs
CREATE TABLE p_costs.daily (workspace_id TEXT, day DATE, resource_id TEXT, class TEXT, micro_usd BIGINT,
  quantity NUMERIC, source TEXT, PRIMARY KEY (workspace_id, day, resource_id, class)); -- usage|rates|cluster|estimate
CREATE TABLE p_costs.hints (id TEXT PRIMARY KEY, workspace_id TEXT, resource_id TEXT, kind TEXT,
  saving_micro_usd BIGINT, evidence JSONB, change_set_id TEXT, state TEXT NOT NULL DEFAULT 'open',
  snoozed_until TIMESTAMPTZ, UNIQUE (resource_id, kind));
-- also: rates (workspace_id, subject, monthly_micro_usd); anomalies (id, resource_id, day, class, expected, actual, cause)
```

## 2. Contracts

| Crate or group | Contents |
|---|---|
| `crates/contracts/telemetry` | (new, T1): `Signal { Logs, Metrics, Traces, Events(Family), Analytics }`; `SignalBatch` (typed records + `LossNotice`); `TelemetrySink` (spec decision 6); registry `TelemetrySinks`; adapters `impl LogDrain for S: TelemetrySink` and `impl MetricPusher for S`; slot `DrainLegs { signal(), upsert_leg(drain, LegSpec), remove_leg, leg_status → LegStatus { lag, sent, state, last_error }, list_legs(workspace) }`; JSON Schemas `ever.{log,metric,span,event,point,loss}.v1`; conformance scenarios K1–K9 (each signal, batch limits, retry on 429 and 5xx, `Retry-After`, `TooLarge` split, signature, TLS failure, test delivery, loss notice first after a gap). |
| `crates/contracts/traces` | (new, T1): `Span`, `SpanBatch`, `TraceQuery`, `TraceStore` and `TraceStores` (decision 16), `sampled(trace_id, rate) -> bool` (the one sampling function, also compiled into the agent and director), `TraceToken` (mint, verify), residency filter `strip(span, mode)`, `ProfileStore`; conformance S1–S8 (write/get, search terms, partition retention, delete workspace, residency, limits, 1 M-span corpus latency, partial traces). |
| `crates/contracts/data-browser` | (new, T1): `DataDriver` (decision 35), `DataDrivers`, `StoreBrowsers`, `Limits`, `Classifier::classify(statement, dialect) → ReadOnly \| Write \| Refused(reason)`, `fingerprint(statement)`, `Masking`; conformance B1–B7 (tree, paging, limits, three read-only layers, classifier corpus, explain, cancel). |
| Additive | `logs::LogEntry { trace_id, span_id }` (default absent); `metrics::catalogue` series of decisions 8, 15, 21, 47; `edge::{TraceContext capability, AccessLine timings, errors::Code (decision 52), director stage ids "telemetry" and "inject", InjectFragment { id, html, when }}`; `build::{BuildPlan.reasons (default empty), BuildRecord, BuildRecords slot}`; `deploy::workload::{Process.metrics as one-or-many, Process.profiling}`; `node-proto::{SpanBatch frame, telemetry.apply, profile.capture}` (older agents ignore them: capability `otlp` false); `billing::UsageReads`, `audit::AuditTail`, `edge::rules::SecurityTail` (read slots: `read_after(cursor, limit)`), default "no provider → the family is not offered". |
| Fakes | `drain-fake`, `traces-fake`, `browse-fake`; `edge-fake` gains trace context and timings; `workload-fake` serves a fake `ever-otel`. |

## 3. Programs, schedules and consumers (H02)

| Name | Kind | What it does |
|---|---|---|
| `drains.deliver` | one job loop per leg (lease 60 s) in each leg owner, body in `crates/drain-delivery` | read after cursor, in storing order → filter, override, sample → batch → `send` → advance; back-off; loss rows; state machine of decision 9 |
| `drains.events` | durable consumer of the outbox + `AuditTail` + `SecurityTail` | feeds the `events` legs |
| `logs.stream` | per-request task (not a program) | stored mode: keyset tail in storing order; live mode: fan-in of source follows |
| `traces.ingest` | handler of `SpanBatch` frames in `compute` → slot `SpanSinks` → `traces` | residency strip, quota factor, store write, derived series, hand to `errors` |
| `traces.budget` | schedule hourly | `usage_daily`, rate factor, `traces.sampling_reduced`; pushes factors in `telemetry.apply` |
| `traces.prune` | schedule daily | create partitions 3 days ahead; drop old ones |
| `errors.detect` | consumer of `SpanSinks` and of a `LogSinks` tap (level ≥ error) | parse, fingerprint, upsert issue, counts, samples; `error.new`, `error.regressed` |
| `errors.spikes` | schedule every 5 minutes | `error.spike`; auto-expire `ignore_until` |
| `webanalytics.salts` | schedule daily 00:00 UTC | new salt, push to nodes, delete salts older than 48 h |
| `webanalytics.vitals` | schedule every 15 minutes | p75 per release from the dataset; `vitals.regressed` |
| `databrowser.reap` | schedule every minute | close idle sessions, revoke their H14 credentials |
| `costs.rollup` | schedule daily 01:00 UTC (hourly for the open day) | `UsageReads` / rates / cluster source → `p_costs.daily`; `cost_micro_usd` series |
| `costs.scan` | schedule daily | anomalies, forecast against budgets, hints |

No action route calls a target, agent or database directly except `databrowser.*` reads, which are bounded by
decision 37's limits and run on the request (documented beside H16's follow exception).

## 4. Agent, edge and runtime changes

| Where | Change |
|---|---|
| Agent module `telemetry` | (in `crates/runner-agent`; a role of the agent binary, no new process): OTLP/HTTP and gRPC servers (`tonic`, `prost`) bound to each environment network's gateway address under the name `ever-otel`; caller → container → workload lookup from the runtime's own table; limits and drop counters; a 32 MiB disk ring; the edge-span builder on the access-log tailer; the collector for `/_ever/a` (hash with the day's salt, bot flag, geo lookup, release stamp) writing through H44's gateway (`dataset.write` on system dataset `web`); the script file. Memory budget 64 MiB. |
| Edge | providers implement `trace_context` (`edge-caddy`: a request-id based `traceparent`, header and access-log fields; `edge-fake`); routes `/_ever/a.js` and `/_ever/a` are compiled for hosts of resources with analytics on; error pages carry `X-Ever-Error`. |
| Director | stage `telemetry` (trace token check, forced sampling, timing marks) and response stage `inject` (fragment table from `EdgeParts`; streaming scan of the first 64 KiB; nonce copy; skip counters). A route enters the director for `inject` only when a fragment applies to it. |
| Kubernetes | the in-cluster agent serves `ever-otel` as a Service per namespace and the collector; without the in-cluster agent `otlp` is false and apps use the public endpoint. |
| H43 runtime | invocation and subrequest spans from the collector's summaries. |
| Builders | `builds.run` prints the plan block and calls `BuildRecords` in `record`. |

## 5. Frontend

`packages/plugins/drains` (list with state, lag and loss; a form per sink kind from its JSON Schema; test delivery;
overrides editor), `traces` (search, histogram, waterfall, compare, settings), `errors` (issue list, issue page with
samples, releases and trace links; cards on the deployment page through an H25 slot), `webanalytics` (overview,
pages, sources, places, devices, events, speed), `databrowser` (tree, grid, editor on a MIT code editor component
already in the kit, plan view, saved queries, the environment banner), `buildinfo` (plan, files, diff, why),
`costs` (charts with the kit `TimeChart`, forecast band, hints with "stage this change"). All pages live under
H25's tabs of spec §5, keyset-paginated, with empty states that explain how to turn the feature on.

## 6. Tests

| Tier | What |
|---|---|
| Unit | sampling function vectors (shared with the director and SDK docs); fingerprint fixtures for eight runtimes; classifier corpus (2,000 statements, three dialects, known bypass attempts); PromQL subset evaluation against golden results; forecast, anomaly and hint arithmetic; HTML injection (chunk boundaries, case, nonce, missing head); visitor hash (two days, two sites). |
| Integration on real Postgres | every program above with crash injection; drains across a worker kill; overrides; loss accounting; stream groups; store partitions; issue lifecycle under the fake clock; audit rows of the browser. |
| Conformance | K1–K9 on five sinks (local OTLP, HTTPS, syslog-TLS and S3 receivers in CI); S1–S8 on `pg`, `traces-columnar` (ClickHouse container) and `traces-fake`; B1–B7 on PostgreSQL, MySQL, MariaDB, Valkey, MongoDB and ClickHouse containers and `browse-fake`; the open metrics format compliance cases on `pg` and `metrics-prom`. |
| End to end | (`node-sandbox`, `kube-sandbox`): scenarios 1–8 of the spec; a headless browser for analytics, vitals and injection; planted secrets, addresses and passwords for every absence assertion, each with a control. |
| Load | A-H54-10 (200 spans/s on one node), A-H54-15 (`ever-one loadtest inject`), 5,000 lines/s per stream. |

## 7. Phases

1. Contracts and delivery crate; `drains` with logs and metrics legs; sinks grown; overrides, loss, health (A-H54-1–5).
2. Events legs (audit, security, platform); `drain-objects`; the live log stream (A-H54-2, 6).
3. Traces: receiver, variables, `pg` store, edge context and spans, search and view, quota (A-H54-7–10).
4. Errors: detection, issues, release links, events (A-H54-11, 12).
5. Data browser: drivers, safety layers, audit, agent tool (A-H54-16–18).
6. Build transparency; the metrics query endpoint; scraping growth; edge error codes (A-H54-19, 21, 22).
7. Web analytics and vitals; the `inject` stage (A-H54-13–15).
8. Costs: rollup, views, forecast, anomalies, hints (A-H54-20).
9. Later: profiles (decision 26), `traces-columnar` at scale, `route: node`, source maps, the traces drain leg for
   `analytics`. Surface parity and docs close every phase (A-H54-23).
