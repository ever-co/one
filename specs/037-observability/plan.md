# Plan H16: observability

Spec: [spec.md](spec.md). Constitution check: spec §8.

## 1. Data model

### 1.1 `p_logs` (owned by `logs`; `records` and `ingest_tokens` unchanged)

```sql
CREATE TABLE p_logs.lines (
  id TEXT NOT NULL,                       -- lowercase ULID
  retention_class SMALLINT NOT NULL CHECK (retention_class IN (7,14,30,90,365)),
  ts TIMESTAMPTZ NOT NULL,
  workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT,
  resource_id TEXT, process_key TEXT, release_id TEXT, target_id TEXT, node_id TEXT,
  deployment_id TEXT, stream TEXT CHECK (stream IN ('stdout','stderr')),
  level TEXT NOT NULL, level_rank SMALLINT NOT NULL, source TEXT NOT NULL,
  route TEXT NOT NULL DEFAULT '', request_id TEXT NOT NULL DEFAULT '',
  attributes JSONB, message TEXT,         -- message only under R79 (spec decision 5)
  search TSVECTOR GENERATED ALWAYS AS (to_tsvector('simple', coalesce(message,''))) STORED,
  xid XID8 DEFAULT pg_current_xact_id(),  -- the storing transaction (decision 11); NULL: from before the column
  PRIMARY KEY (retention_class, ts, id)
) PARTITION BY LIST (retention_class);
-- each class: PARTITION BY RANGE (ts); day partitions p_logs.lines_c<class>_<yyyymmdd>
-- per day partition: (workspace_id, resource_id, ts DESC, id DESC); (workspace_id, ts DESC) WHERE level_rank >= 30;
--                    GIN (search) WHERE message IS NOT NULL;
--                    (workspace_id, xid, ts, id) WHERE message IS NOT NULL AND xid IS NOT NULL  -- the drains' order
CREATE TABLE p_logs.settings (workspace_id TEXT PRIMARY KEY, retain_bodies TEXT NOT NULL DEFAULT 'inherit'
  CHECK (retain_bodies IN ('inherit','off')), access_log TEXT NOT NULL DEFAULT 'sampled',
  updated_by TEXT, updated_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_logs.drains (
  id TEXT PRIMARY KEY,                    -- drn_<ulid>
  workspace_id TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL,
  mode TEXT NOT NULL CHECK (mode IN ('durable','best-effort')),
  config JSONB NOT NULL, secret_sealed TEXT,           -- sealed_columns entry (AAD logs-drain:<id>)
  filters JSONB NOT NULL DEFAULT '{}', enabled BOOLEAN NOT NULL DEFAULT true,
  last_xid XID8 DEFAULT pg_snapshot_xmin(pg_current_snapshot()), last_ts TIMESTAMPTZ, last_id TEXT,  -- the cursor
  cursor_ts TIMESTAMPTZ, cursor_id TEXT,  -- the latest time sent: where a drain from before `last_xid` goes on from
  failing_since TIMESTAMPTZ, paused_reason TEXT,
  dropped_total BIGINT NOT NULL DEFAULT 0, created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now());
```

### 1.2 `p_observe` (owned by `observe`; may live in `ONE_OBSERVE_DATABASE_URL`)

```sql
CREATE TABLE p_observe.series (id BIGSERIAL PRIMARY KEY, workspace_id TEXT NOT NULL, name TEXT NOT NULL,
  labels JSONB NOT NULL, labels_hash BYTEA NOT NULL, resource_id TEXT, node_id TEXT,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), last_seen_at TIMESTAMPTZ NOT NULL,
  UNIQUE (workspace_id, name, labels_hash));
CREATE TABLE p_observe.samples_1m (series_id BIGINT NOT NULL, bucket TIMESTAMPTZ NOT NULL,
  avg REAL, min REAL, max REAL, last REAL, count SMALLINT NOT NULL,
  PRIMARY KEY (series_id, bucket)) PARTITION BY RANGE (bucket);          -- daily
CREATE TABLE p_observe.samples_1h (LIKE p_observe.samples_1m) PARTITION BY RANGE (bucket);  -- monthly
CREATE TABLE p_observe.traffic_top (workspace_id TEXT NOT NULL, host TEXT NOT NULL, bucket TIMESTAMPTZ NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('path','referrer','country')), key TEXT NOT NULL, count BIGINT NOT NULL,
  PRIMARY KEY (workspace_id, host, bucket, kind, key)) PARTITION BY RANGE (bucket);  -- hourly buckets, monthly parts
CREATE TABLE p_observe.dashboards (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT,
  name TEXT NOT NULL, panels JSONB NOT NULL, created_by TEXT, updated_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_observe.alert_rules (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, scope JSONB NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('metric','log','absence','uptime')), expr JSONB NOT NULL,
  for_s INT NOT NULL DEFAULT 300, resolve_for_s INT NOT NULL DEFAULT 60, severity TEXT NOT NULL,
  labels JSONB NOT NULL DEFAULT '{}', summary TEXT NOT NULL, runbook_url TEXT, builtin TEXT,
  enabled BOOLEAN NOT NULL DEFAULT true, created_by TEXT, updated_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_observe.alert_states (rule_id TEXT NOT NULL, labels_hash BYTEA NOT NULL, labels JSONB NOT NULL,
  state TEXT NOT NULL, since TIMESTAMPTZ NOT NULL, value DOUBLE PRECISION, transitions JSONB NOT NULL DEFAULT '[]',
  acked_by TEXT, acked_at TIMESTAMPTZ, PRIMARY KEY (rule_id, labels_hash));
CREATE TABLE p_observe.silences (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, matchers JSONB NOT NULL,
  starts_at TIMESTAMPTZ NOT NULL, ends_at TIMESTAMPTZ NOT NULL, reason TEXT NOT NULL, created_by TEXT NOT NULL);
CREATE TABLE p_observe.uptime_checks (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT,
  resource_id TEXT, kind TEXT NOT NULL, target TEXT NOT NULL, config JSONB NOT NULL, secret_sealed TEXT,
  interval_s INT NOT NULL DEFAULT 60, timeout_s INT NOT NULL DEFAULT 10, failure_threshold INT NOT NULL DEFAULT 2,
  vantages JSONB NOT NULL, auto BOOLEAN NOT NULL DEFAULT false, state TEXT NOT NULL DEFAULT 'unknown',
  next_run_at TIMESTAMPTZ NOT NULL, heartbeat_token_hash TEXT UNIQUE, enabled BOOLEAN NOT NULL DEFAULT true);
CREATE TABLE p_observe.uptime_incidents (id TEXT PRIMARY KEY, check_id TEXT NOT NULL, started_at TIMESTAMPTZ NOT NULL,
  ended_at TIMESTAMPTZ, cause TEXT NOT NULL);
CREATE TABLE p_observe.events (id TEXT NOT NULL, occurred_at TIMESTAMPTZ NOT NULL, workspace_id TEXT NOT NULL,
  project_id TEXT, environment_id TEXT, resource_id TEXT, node_id TEXT, kind TEXT NOT NULL, severity TEXT NOT NULL,
  title TEXT NOT NULL, detail JSONB NOT NULL DEFAULT '{}', actor TEXT, source TEXT NOT NULL, audit_id TEXT,
  source_event_id TEXT, PRIMARY KEY (occurred_at, id)) PARTITION BY RANGE (occurred_at);   -- monthly
CREATE UNIQUE INDEX ON p_observe.events (source_event_id, occurred_at) WHERE source_event_id IS NOT NULL;
CREATE TABLE p_observe.exports (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, kind TEXT NOT NULL,
  config JSONB NOT NULL, secret_sealed TEXT, filters JSONB NOT NULL DEFAULT '{}', last_pushed_bucket TIMESTAMPTZ,
  failing_since TIMESTAMPTZ, enabled BOOLEAN NOT NULL DEFAULT true);
CREATE TABLE p_observe.settings (workspace_id TEXT PRIMARY KEY, client_address TEXT NOT NULL DEFAULT 'anonymised');
```

## 2. Contracts

- `crates/contracts/logs`: `LogEntry` fields `resource_id`, `process_key`, `release_id`, `target_id`, `node_id`,
  `stream` (all `Option`, `skip_serializing_if`, so Zero records serialise byte-for-byte unchanged; a golden test);
  `LogDrain { kind, config_schema, validate, send(&DrainBatch, key), test }`, `LogDrains` registry.
- `crates/contracts/metrics` (new, depends on `core` only): `catalogue::SERIES` (name, unit, kind gauge|counter|rate,
  allowed labels), `MetricBatch { node, at, samples: [(name, labels, avg, min, max, last, count)], traffic }`,
  `MetricQuery`, `MetricsStore` + `MetricsStores` slot, `MetricPusher` + `MetricPushers`, `conformance` module.
- `crates/contracts/node-proto` (H04, additive, negotiated): `LogBatch` hosting fields, `logs.range { cursor }`,
  `metrics.ring { process?, since }`, `probe.run { check }` → `ProbeResult`, `MetricBatch.traffic`.

## 3. Programs and schedules (H02)

| Program / job | Steps |
|---|---|
| `alerts.evaluate` (one per workspace, reconcile helper, exclusivity `observe-alerts`) | `load_rules` → `query_groups` (one store query per group) → `transition` (state machine, writes `alert_states` + outbox `alert.*`) → `Wait 30 s` |
| `drains.deliver` (one per durable drain) | `read_after(cursor)` in storing order, below the snapshot's `xmin` (≤ 1,000 lines) → `send` (idempotency key = drain id + last line id) → `advance_cursor` → `Wait` (2 s when caught up) ; 24 h failing → `pause` |
| `observe.export` (one per export) | `collect(bucket)` → `push` → `advance` → `Wait 60 s` |
| job `observe.uptime.run` (claimed every 5 s, `SKIP LOCKED`) | run at each vantage (probe role or `probe.run`) → record samples → majority rule → state change + incident + outbox `uptime.*` |
| schedule `logs.prune` (exists, hourly) | create partitions 3 days ahead → drop expired day partitions per class |
| schedule `observe.rollup` (every 5 min) | fold closed hours into `samples_1h`; drop expired `samples_1m`/`samples_1h`/`events`/`traffic_top` partitions |
| schedule `observe.heartbeat` (every 60 s, when `ONE_HEARTBEAT_URL` is set) | GET the URL from the worker |

## 4. Ingest paths

1. Agent → link → `compute` → `LogSinks::write` (hosting batch) → `logs`: level/attributes normalised, R79 filter,
   rate limit per workspace (token bucket in memory, per replica of `serve`; limits from H24's slot), best-effort drain
   queues fed before the R79 filter, `COPY` into the day partition, one coalesced `logs.appended` per project per second
   (fields `project`, `count`: entries are not put on the hub for hosting records; the page refetches or follows).
2. Agent → link → `compute` → `MetricsStores::write` → `pg` store: series upsert (cache of `labels_hash → id`), binary
   `COPY` into `samples_1m`, `traffic_top` upsert; cardinality guard against the quota.
3. Agent `event` frames → `compute` outbox `node.event` → `observe` consumer → `p_observe.events`.

## 5. HTTP surface

`logs`: `GET /v1/logs/resources/{id}` (query), `GET /v1/logs/resources/{id}/follow` (SSE response),
`GET /v1/logs/resources/{id}/histogram`, `GET /v1/logs/export`, `GET|POST /v1/logs/drains`,
`PATCH|DELETE /v1/logs/drains/{id}`, `POST /v1/logs/drains/{id}/test`, `GET|PUT /v1/logs/settings`.
`observe`: `POST /v1/observe/metrics/query`, `GET /v1/observe/series`, `GET /v1/observe/resources/{id}/live`,
`/v1/observe/dashboards[/{id}]`, `/v1/observe/uptime[/{id}[/run]]`, `/v1/observe/alerts/rules[/{id}[/test]]`,
`GET /v1/observe/alerts`, `POST /v1/observe/alerts/{rule}/{labels_hash}/ack`, `/v1/observe/silences[/{id}]`,
`GET /v1/observe/events`, `/v1/observe/exports[/{id}[/test]]`, `GET /v1/observe/prometheus`,
`POST /v1/observe/heartbeat/{token}` (token only, no session), `GET|PUT /v1/observe/settings`. Topic
`observe:<workspace>` (`alert.*`, `uptime.*`, `metrics.flushed`, `observe.event`) with allow-listed fields.

## 6. Frontend

`packages/plugins/logs`: resource Logs tab (H25 `resourceTabs`), search bar with grammar hints and chips, volume
histogram, follow toggle, merged history/source view, download, drains page (team). `packages/plugins/observe`:
resource Metrics and Events tabs; node, database, traffic and project dashboards; Fleet page; Alerts (firing list,
rules editor with a live preview chart, silences); Uptime (checks, incidents, uptime %); exports page; custom dashboard
editor. Charts through the kit `TimeChart` (uPlot, lazy chunk).

## 7. Tests

Unit: level detection and folding fixtures, grammar parser (property tests), alert state machine (fake clock), traffic
path normalisation, anonymisation. Integration on real Postgres: partitions and drops, R79 modes with planted bodies,
R74 isolation, drains durability with a killed worker, `pg` store conformance, separate-database routing, events
consumer. Sandbox: agent collectors against `stress-ng`, source follow and range, uptime fixtures, the scenario 3
alert end to end with `notify-fake`. CI services: Prometheus and VictoriaMetrics containers for `metrics-prom`; local OTLP,
HTTP and syslog receivers for drains. Load: seeded corpus (10 M lines, 40,000 series × 30 days).

## 8. Phases

1. Logs: hosting fields, partitions, sink path, R79 modes, retention classes (A-H16-1…3, 5); 2. source reads, search,
histogram, export (A-H16-4, 6); 3. drains (A-H16-7); 4. metrics contract, collectors, `pg` store, `metrics-prom`,
separate database (A-H16-8…10, 15); 5. dashboards, fleet, traffic (A-H16-14); 6. alerts, silences, uptime (A-H16-11,
12); 7. events, explain, heartbeat, staff rules (A-H16-13); 8. console, CLI, MCP, docs (`logs.md` updated; `metrics.md`,
`alerts.md`, `uptime.md`) (A-H16-16).
