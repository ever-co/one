# Spec H16: Observability — logs, metrics, dashboards, alerts, uptime checks, events

**Parents:** [H03](../024-compute-targets/spec.md) decision 1 (`logs` and `metrics` verbs), [H06](../027-edge-domains-tls/spec.md)
(the edge that writes access logs), [target architecture](../hosting/01-target-architecture.md) §5.1 ("host metrics
(cgroups + /proc)"), D-H0 ([H01](../022-resource-model/spec.md) §0).

---

## 1. What this adds

| Piece | Where |
|---|---|
| **Hosting log sources** in the existing `logs` plugin: container stdout/stderr, build output, edge access logs, agent and engine events, keyed by resource, process, replica, release and node | `crates/plugins/logs` (extended); `crates/contracts/logs` (`LogEntry` gains optional hosting fields) |
| **Partitioned storage** with retention classes, full-text search and a small query language | `p_logs.lines` (list by retention class, range by day) |
| **Source reads**: follow and range straight from the target, nothing stored | `logs` over H03 `WorkloadTarget::logs` |
| **Log drains** to external backends | `LogDrains` registry in `crates/contracts/logs`; plugins `drain-otlp`, `drain-http`, `drain-syslog`, `drain-fake` |
| **Metrics** for nodes, containers, volumes, databases, the edge and VMs, collected by agents and clusters | new plugin `observe`; new contract `crates/contracts/metrics` |
| **Metric storage**: Postgres partitions by default; a Prometheus-compatible store as an optional provider | `observe` built-in `pg` store; plugins `metrics-prom`, `metrics-fake` |
| **Dashboards**: built-in (node, resource, database, traffic, fleet, project) and custom | `observe` + `packages/plugins/observe` |
| **Alert rules**: metric thresholds, log match counts, absence, uptime; states, silences, acknowledgements | `observe` (program `alerts.evaluate`) |
| **Uptime checks**: HTTP(S), TCP, TLS expiry, DNS, heartbeat; from One's probe workers and from nodes | `observe` (`p_observe.uptime_checks`) |
| **Events timeline** per resource and node, also used as chart annotations | `observe` (`p_observe.events`, durable consumer) |
| **Traffic analytics** from edge access logs | agent aggregates → `observe` series and top-N tables |

## 2. User scenarios

1. **Logs of a running app (P1).** On `web`'s Logs tab a user sees the last 15 minutes of three replicas, types
   `level>=warn process:web "timeout"`, then follows live. *Test:* `node-sandbox` app writing numbered lines; query
   returns them in order; followed lines appear within 2 s of being written.
2. **Bodies not stored (P1).** On an installation that stores no log bodies (R79), the Logs tab still shows full lines
   for the period still on the node, read from the source. *Test:* `p_logs.lines.message` is NULL for every row; the
   tab shows bodies; control with storage on.
3. **A CPU alert reaches a chat channel (P1).** Rule `avg(proc_cpu_percent) > 80 over 5m` on `web`; a
   stress command runs; the alert fires within 6 minutes and H17 delivers it; it resolves after the stress stops.
   *Test:* fake clock + `metrics-fake`, then the sandbox with the real agent and the `notify-fake` channel.
4. **Uptime (P1).** `https://shop.acme.com/healthz` is checked every 60 s from two vantage points; two consecutive
   failures from both → `down`, an event and a notification; recovery → `up`; a certificate expiring in 10 days warns.
   *Test:* local fixtures that fail on command.
5. **Database, traffic, export (P2).** A PostgreSQL resource shows connections, cache hit ratio, transactions/s, size
   and lag; the Traffic dashboard shows requests by status class, latency percentiles, top paths and referrers with
   anonymised addresses; a team sends logs to its OTLP collector and metrics to its remote-write endpoint. *Test:*
   pgbench (values within 10 %), a load generator with a known mix, local receivers counting every record once.
6. **What happened? (P1).** The Events tab lists, in order: deploy started, OOM kill of replica 2, restart, alert
   firing, variable changed by Alice, rollback; deploys are markers on every chart. *Test:* scripted sandbox sequence.

## 3. Decisions

### 3.1 Logs

1. **The `logs` plugin is extended, not replaced.** Zero records, `p_logs.records`, `POST /v1/logs/ingest` and their
   tests are unchanged (A-H16-1). Hosting records use the same `LogEntry` (R78, R106) with new optional fields:
   `resourceId`, `processKey` (`<process>/<replica>`), `releaseId`, `targetId`, `nodeId`, `stream` (`stdout`|`stderr`).
2. **Source mapping:** container stdout/stderr → `runtime`; build output (H11) → `build` (`deploymentId` + attribute
   `buildId`); edge access log (H06) → `request` (`route` = host+path, attributes `method`, `path` (no query string),
   `status`, `duration_ms`, `bytes_out`, `upstream`, `client_ip` per decision 21, `ua_family`, `referrer_host`); agent
   and engine events (OOM kill, restart, pull, probe failure, disk pressure) → `system`. Terminal and console bytes
   never arrive here (R79; H18).
2a. **Database logs:** a database resource's (H14) engine output — errors, and slow-query lines when H14
   enables slow-query capture — ships as `runtime` records with the database's `resourceId`, under the same retention,
   search grammar and drains as app lines, so a project's query `level>=warn` spans its app and its database.
3. **Levels of raw lines** are detected per line: JSON lines (`level`, `severity`, `lvl`), logfmt `level=`, prefixes
   (`ERROR`, `WARN`, `[error]`, `E1107`), else `info`; stderr is kept as `stream: stderr` (filterable, tinted), not
   promoted to an error. Continuation lines (leading whitespace, `at `, `Caused by`, `Traceback`) within 50 ms of the
   previous line of the same replica are folded into one record. A record keeps at most 8 KiB (`MAX_MESSAGE`); longer
   ones get `attributes.truncated = true` (the source read still returns the whole line).
4. **Shipping:** the agent (H05 `logs` module) sends `LogBatch` frames (≤ 500 records, ≤ 256 KiB or 2 s) on the link
   (H04); `compute` writes them through the `LogSinks` slot (no ingest token: the link is authenticated). Offline, the
   agent keeps a 64 MiB on-disk ring per node (`/var/lib/ever-one/logbuf`), oldest dropped first, drops counted and
   reported (H04 decision 9). Kubernetes: H07's in-cluster agent follows pod logs and ships the same batches; a cluster
   reached in apply mode without that agent has `logs_ship: false` and offers source reads only.
5. **Residency (R79) stays as written.** A body is stored only when the installation allows it, the source may keep
   bodies, and it does not look like content. The installation switch gains one value: `ONE_LOGS_RETAIN_BODIES` =
   `0` | `1` | `hosting` (`hosting` stores bodies of records that carry a `resourceId`, never of Zero records). A
   workspace setting `retain_bodies` (`inherit` | `off`) can only narrow it. The hosted installation's value is
   Q-H16-1.
6. **Source reads** (`follow`, `range`) read the target through H03's `logs` verb: on nodes the engine's local log
   files (H05 decision 12: 10 MiB × 5 per container), on Kubernetes the pod log API (`previous=true` for the last
   crashed container). Nothing is stored and nothing goes through the outbox: `GET /v1/logs/resources/{id}/follow` is
   an SSE response of its own with a 1,024-line buffer; a slow client is dropped and resumes from its last cursor
   (`<node>:<container>:<ts>`). The Logs tab merges stored history with source reads by `(ts, node, process)` and fills
   missing bodies from the source while the node still holds them (Q-H16-2).
7. **Storage:** `p_logs.lines` is LIST-partitioned by retention class (`7`, `14`, `30`, `90`, `365` days) and each
   class RANGE-partitioned by day. The prune job (`logs.prune`, hourly) creates partitions 3 days ahead and **drops**
   day partitions older than their class; nothing is deleted row by row. A workspace's class follows its plan (decision
   9); a change applies to new lines. Hosting queries read `lines`; a workspace-wide query reads `records` and `lines`
   in one keyset query (R74).
8. **Search:** a `simple` full-text index on stored bodies (generated `tsvector`, GIN per partition) plus B-tree
   indexes on `(workspace_id, resource_id, ts DESC, id DESC)` and `(workspace_id, ts DESC) WHERE level_rank >= 30`.
   Query grammar (`q`): words and `"phrases"` (prefix full text), `-word`, `level>=warn`, `source:runtime`,
   `process:web`, `replica:2`, `release:rel_…`, `stream:stderr`, `node:fra-1`, `status:5xx`, `path:/api/*`; time by
   `since`/`until`; results keyset-paginated (limit ≤ 500). `GET …/histogram?interval=1m` feeds the volume bar. No
   regular expressions in v1.
9. **Retention and rate per plan** (numbers are H24 quotas, read through its slot): retention Hobby 14, Pro 30,
   Enterprise 90 days (installation cap `max_retention_days` 365); ingest Hobby 6,000, Pro 60,000, Enterprise 600,000
   lines/min per workspace. Lines over the rate are dropped at ingest and replaced by one `system` record per minute
   ("N lines dropped: rate limit"); source reads are unaffected.
10. **Export:** `GET /v1/logs/export?format=ndjson|text` streams ≤ 1 GiB of a time range; build logs download as text.
11. **Drains:** `LogDrain` trait (`kind`, `config_schema`, `send(batch)`, `test`) and `LogDrains` registry in
    `crates/contracts/logs`. Providers: `drain-otlp` (OTLP/HTTP logs, protobuf or JSON, any OTLP backend), `drain-http`
    (NDJSON POST, gzip, signed like `webhooks`: Standard Webhooks headers), `drain-syslog` (RFC 5424 over TLS, octet
    counting), `drain-fake`. A drain (`p_logs.drains`) has filters (projects, environments, resources, sources, minimum
    level) and labels (`workspace`, `project`, `environment`, `resource`, `process`, `release`, `node`). Mode
    `durable` (requires stored bodies): a per-drain cursor over `lines`, at-least-once, retries with back-off, paused
    after 24 h of failures with an event; mode `best-effort`: fed from the ingest stream before the residency filter,
    a bounded queue (10,000 records), drops counted. Endpoints use `crates/outbound::public` (https, public addresses).
    The `durable` cursor follows the order lines are **stored** in, `(xid, ts, id)`, `xid` being the storing
    transaction. It never follows `ts` alone: that is the clock of the server that wrote the line, so a line stored late
    or written by a clock that is ahead would hide others for good. Only transactions below the snapshot's `xmin` are
    read, as for the outbox, so no line can be stored behind the cursor, whichever server stores it; a long writing
    transaction delays lines and loses none.

### 3.2 Metrics

12. **Node collection** (H05 agent `stats`), every 10 s: node from `/proc/stat`, `/proc/meminfo`, `/proc/loadavg`,
    `/proc/net/dev`, `/proc/diskstats`, `statvfs` per mount and PSI (`/proc/pressure/{cpu,memory,io}`); per container
    from cgroup v2 (`cpu.stat` usage and throttling, `memory.current`, `memory.max`, `memory.events` `oom_kill`,
    `io.stat`, `pids.current`) and the container's netns `net/dev`. The agent keeps a 1-hour 10-s ring in memory (live
    charts, source reads) and ships 60-s aggregates (`avg`, `min`, `max`, `last`, `count`) in `MetricBatch` frames.
13. **The series catalogue is closed** (names, units, labels in `crates/contracts/metrics::catalogue`): node
    `node_cpu_percent`, `node_load1`, `node_memory_{used,total}_bytes`, `node_swap_used_bytes`,
    `node_disk_{used,total}_bytes{mount}`, `node_disk_{read,write}_bytes_rate`, `node_net_{rx,tx}_bytes_rate{iface}`,
    `node_pressure_{cpu,memory,io}`; process replica `proc_cpu_percent` (of its limit), `proc_cpu_cores`,
    `proc_cpu_throttled_percent`, `proc_memory_bytes`, `proc_memory_limit_bytes`, `proc_oom_kills_total`,
    `proc_restarts_total`, `proc_net_{rx,tx}_bytes_rate`, `proc_disk_{read,write}_bytes_rate`, `proc_pids`; volume
    `volume_{used,total}_bytes` (H13); edge `edge_requests_rate{status_class}`, `edge_latency_ms{q}`,
    `edge_bytes_out_rate`, `edge_upstream_errors_rate`; database `db_connections`, `db_connections_max`,
    `db_cache_hit_ratio`, `db_tps`, `db_size_bytes`, `db_replication_lag_seconds`, `db_deadlocks_total`,
    `kv_memory_bytes`, `kv_ops_rate`, `kv_hit_ratio`, `kv_evictions_rate` (per engine family, H14 adds others); uptime
    `uptime_up`, `uptime_latency_ms`; VM `vm_*`, `vmhost_*` (H31). Labels: `workspace`, `project`, `environment`,
    `resource`, `process`, `replica`, `node`, `target`, `mount`, `iface`, `location`, `q`, `status_class`.
14. **Kubernetes:** H07's in-cluster agent reads the kubelet summary API through the API server (or `metrics.k8s.io`)
    every 30 s and ships the same `proc_*` and `node_*` series; without either source the target's `metrics`
    capability is false and the console says so.
15. **Databases:** H14's `database-engine` contract supplies a `MetricProbe` per engine (a read-only monitoring
    credential reference and the statements/commands); the agent on the hosting node (or the in-cluster agent) runs it
    every 30 s against the local instance. Slow-query capture is H14's.
16. **App metrics (P2):** a process may declare `metrics: { port, path }` (H01 workload, additive); the agent scrapes
    Prometheus text format every 30 s, prefixes names `app_`, and keeps at most 200 series per process (excess dropped,
    counted, reported as a `system` record).
17. **The `metrics` contract** (T1): `MetricsStore` (`write(batch)`, `query(MetricQuery)`, `series(matchers)`,
    `delete_workspace`), slot `MetricsStores` (one active), `MetricQuery { series, matchers, from, to, step, agg:
    avg|min|max|sum|last|p95, group_by }` with automatic step (60 s ≤ 6 h, 5 min ≤ 2 days, 1 h beyond). Providers: the
    built-in `pg` store in `observe`; `metrics-prom` (Prometheus remote-write 1.0 for writes, the Prometheus HTTP query
    API for reads; works with Prometheus and VictoriaMetrics, both Apache-2.0); `metrics-fake`. One conformance suite.
18. **The `pg` store:** `p_observe.series` (one row per workspace × name × label set, hashed), `p_observe.samples_1m`
    (daily partitions, `avg/min/max/last real`, `count smallint`), `p_observe.samples_1h` (monthly partitions), written
    by binary `COPY` in 10-s batches; the `observe.rollup` schedule folds closed hours into `samples_1h`. Retention of
    1-minute data by plan (Hobby 7, Pro 14, Enterprise 30 days), 1-hour data 400 days; raw 10-s data is never stored
    centrally. `ONE_OBSERVE_DATABASE_URL` puts the store in its own database with its own pool (≤ 4 connections), so
    metric writes never use the main pool (a Postgres cluster shared with other apps has few connections to spare).
19. **Cardinality guard:** active series per workspace are a plan quota (Hobby 2,000, Pro 50,000, Enterprise 500,000);
    new series beyond it are dropped and counted (`observe_series_dropped_total`, a `system` record once per hour).
20. **Live:** the hub carries one coalesced `metrics.flushed { resource_ids, minute }` per workspace per minute on topic
    `observe:<workspace>` and the page refetches; the "last 10 minutes at 10 s" view reads the agent ring through H03's
    `metrics` verb every 10 s while visible.
21. **Traffic analytics:** the agent aggregates the edge access log per host per minute: counts by status class, a
    fixed-bucket latency histogram (→ p50/p95/p99), bytes, top 50 paths (numeric, UUID and hash segments normalised to
    `:id`), top 20 referrer hosts and, only when the operator supplies an MMDB GeoIP database (none is bundled), top 20
    countries. Individual `request` records are shipped per route setting `access_log: full | sampled | off` (default
    `sampled`: every status ≥ 400 plus 10 % of the rest above 10 requests/s). Client address mode per workspace:
    `anonymised` (default: IPv4 /24, IPv6 /48), `full`, `off`.
22. **Export:** `GET /v1/observe/prometheus` (text exposition of every series' last minute; API key with
    `observe:read`; ≤ 50,000 series per scrape); metric exports (`p_observe.exports`) push every 60 s through the
    `MetricPushers` registry in `crates/contracts/metrics`: `metrics-prom` (remote-write, basic or bearer auth),
    `drain-otlp` (OTLP metrics), `drain-http` (NDJSON), `drain-fake`.

### 3.3 Dashboards

23. **Built-in dashboards** generated from the catalogue: Node (CPU, memory, disks, network, pressure, top-10
    containers), Resource (per process CPU, memory against limit, restarts, network; edge requests, latency), Database
    (engine panels), Traffic (decision 21), Fleet (every node with CPU/memory/disk sparklines, sorted by pressure,
    filtered by label or server group), Project (resource health tiles, top consumers). Ranges 15 min to 30 days and
    custom; events (decision 31) drawn as annotations; charts by uPlot (MIT) through the kit `TimeChart` (H25).
24. **Custom dashboards:** `p_observe.dashboards` (≤ 30 panels; a panel = a `MetricQuery` + `line|area|bar|stat|table`
    + thresholds), workspace- or project-scoped, exported and imported as JSON.

### 3.4 Alerts

25. **Rules** (`p_observe.alert_rules`): scope (workspace, project, environment, resource, node, target, or a label
    selector), kind and expression, `for` (default 5 min), severity `info|warning|critical`, `resolve_for` (default
    60 s) with an optional resolve threshold (hysteresis), labels used by H17 routing, summary template and runbook URL.
    Kinds: `metric` (`agg(series{matchers}) op threshold over window`); `log` (`count(q) op threshold within window`;
    without stored bodies `q` may use metadata terms only); `absence` (a series or a heartbeat missing for the window);
    `uptime` (a check `down` for `for`). Event outcomes (deploy failed, crash loop, backup failed) are H17 catalogue
    events, not rules.
26. **Evaluation:** one long-lived program per workspace, `alerts.evaluate` (H02 reconcile helper), ticking every 30 s;
    rules are grouped so the `pg` store runs one query per group. States per (rule, label set): `inactive` → `pending`
    → `firing` → `resolved`; more than 4 transitions in 30 minutes → `flapping` (one notice, then quiet until stable for
    15 minutes). Every transition is an outbox event (`alert.pending|firing|resolved|flapping`, allow-listed fields) on
    topic `observe:<workspace>`; H17 routes it.
27. **Silences** (`p_observe.silences`: matchers, start, end, reason) suppress notifications, never state;
    **acknowledging** a firing alert (`observe.alerts.ack`) stops H17 repeats until it resolves.
28. **Default rules** created with every workspace (editable, each can be disabled): node disk > 85 % warning and
    > 95 % critical for 5 min; node memory > 90 % for 10 min warning; node CPU > 90 % for 15 min warning; process memory
    > 90 % of its limit for 10 min warning; volume > 85 % warning; database connections > 85 % of maximum warning.
    Rules per workspace are a plan quota (Hobby 10, Pro 200, Enterprise 2,000).

### 3.5 Uptime checks

29. **Checks** (`p_observe.uptime_checks`): kinds `http` (method, headers (sealed), expected statuses default
    `200-399`, optional body contains / not contains, ≤ 5 redirects), `tcp` (connect), `tls` (chain validity and expiry,
    warning at 14 days), `dns` (name resolves, optionally to an expected value), `heartbeat` (the app or a cron job calls
    `POST /v1/observe/heartbeat/{token}`; missing for the interval → down). Interval 30–3,600 s (default 60), timeout
    default 10 s. A check is `down` when the last `failure_threshold` (default 2) runs failed at a majority of its
    vantage points. Incidents (`p_observe.uptime_incidents`) give 24 h, 30-day and 90-day uptime percentages.
30. **Vantage points:** One's probe role (inside `ever-one worker`, using `crates/outbound::public`: https/http to
    public addresses only) and, by choice, the workspace's own nodes through a new `node-proto` command `probe.run` (may
    reach private addresses: the workspace's own network). Due checks are claimed with `FOR UPDATE SKIP LOCKED` every
    5 s. Every public route of a `production` resource gets an `http` check of its readiness path by default (opt-out
    per resource); checks count against a plan quota (Hobby 5, Pro 100, Enterprise 1,000).

### 3.6 Events timeline, assistant, One itself

31. **Events** (`p_observe.events`, monthly partitions, kept 90 days; Enterprise 365): `kind`, `severity`, `title`,
    allow-listed `detail`, `actor`, `source`, subject ids, `occurred_at`, the `audit_id` when a person caused it. Fed by
    a durable consumer of outbox events (deployments, builds, resources, failed or overdue programs, alerts, uptime,
    domains and certificates, backups, jobs, variable changes, scaling) and by agent `event` frames that `compute`
    publishes as `node.event` (OOM, die, health status, disk pressure, image pruned). It is not the audit log (H23).
    `GET /v1/observe/events` with filters, keyset pagination, live on `observe:<workspace>`.
32. **Explain (P2):** "Explain" on a log selection or a failed deployment opens the assistant with the excerpt (≤ 200
    lines) attached as data, never as instructions (constitution IX); AI at cost. Action `logs.explain`.
33. **One itself:** `/metrics`, `/healthz`, `/readyz`, `otlp` stay; `ONE_HEARTBEAT_URL` (optional) is called by the
    worker every 60 s while healthy (an external dead-man switch); staff rules (P2) run the same engine over One's own
    gauges (`one_consumer_lag_seconds`, `one_programs_overdue`, outbox backlog) and route to H17's staff channels.

### 3.7 Surfaces and permissions

34. **Permissions:** `logs:read`, `logs:manage` (drains, workspace log settings), `observe:read`, `observe:write`
    (dashboards, checks, rules, silences, acknowledgements), `observe:manage` (exports, traffic and address settings).
    Viewers hold the `:read` tokens; per-environment bindings come from H23.
35. **Actions** (REST, CLI, MCP, assistant, console): `logs.query`, `logs.follow` (REST and CLI stream; MCP returns the
    last 200 lines), `logs.export`, `logs.explain`, `logs.drains.create|update|delete|test`, `observe.metrics.query`,
    `observe.dashboards.create|update|delete`, `observe.uptime.create|update|delete|run`,
    `observe.alerts.rules.create|update|delete|test`, `observe.alerts.list|ack`, `observe.silences.create|delete`,
    `observe.events.list`, `observe.exports.create|update|delete|test`; REST under `/v1/logs/…` and `/v1/observe/…`
    (plan §5); CLI `ever-one logs <resource> [--follow] [--since 1h] [--q '…'] [--json]`, `ever-one logs drains …`,
    `ever-one metrics <resource> [--series …]`, `ever-one uptime|alerts …`, `ever-one events <resource>`.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/logs` | T1 | `LogEntry` hosting fields; `LogDrain` trait, `LogDrains` registry |
| `crates/contracts/metrics` | T1 | new: series catalogue, `MetricBatch`, `MetricQuery`, `MetricsStore` + slot, `MetricPusher` + registry, conformance scenarios |
| `crates/contracts/node-proto` | T1 | `MetricBatch` traffic tables, `logs.range` cursor, `probe.run`, `metrics.ring` (H04 additive) |
| `crates/plugins/logs` | T4 | `p_logs.lines` + partitions, hosting sink path, source reads, search, export, drains delivery, settings |
| `crates/plugins/observe` | T4 | new: `pg` store, rollups, dashboards, alerts, silences, uptime, events, traffic, exports, heartbeat |
| `crates/plugins/{drain-otlp,drain-http,drain-syslog,drain-fake}` | T4 | new drain and push providers |
| `crates/plugins/{metrics-prom,metrics-fake}` | T4 | new store and push providers |
| `crates/plugins/compute` | T4 | forwards `LogBatch`/`MetricBatch`/`event` frames into the slots; publishes `node.event` |
| `crates/runner-agent` (agent) | — | level detection, folding, log ring, cgroup collector, aggregates, traffic aggregation, `probe.run`, app scrape |
| `packages/plugins/{logs,observe}` | — | Logs, Metrics, Events tabs; dashboards, fleet, alerts, uptime, drains and exports pages |

## 5. Acceptance criteria

- **A-H16-1** Every existing `logs` test passes unchanged; Zero records go to `p_logs.records` under R79.
- **A-H16-2** Sandbox container lines are stored within 5 s with resource, process, replica, release and node; level
  detection passes the fixture set (JSON, logfmt, prefixes, stack traces folded).
- **A-H16-3** With `ONE_LOGS_RETAIN_BODIES` unset, no `lines.message` is stored; with `hosting`, hosting bodies are
  stored and Zero bodies are not; HTML bodies are refused in every mode (a planted body proves each check).
- **A-H16-4** Follow shows a written line within 2 s; a slow client is dropped and resumes from its cursor; Postgres and
  the outbox receive zero writes during a follow (statement counters; control: stored ingest writes).
- **A-H16-5** Prune drops whole day partitions per class under the fake clock (catalog check, no row `DELETE`); no
  workspace reads another's lines (R74 test with a foreign-workspace control row).
- **A-H16-6** Every grammar operator is tested; a one-hour single-resource query over 10 M seeded lines has p99 ≤ 300 ms.
- **A-H16-7** Drains: `durable` delivers every record once across a worker kill (no gaps), whatever its timestamp: one
  stored after a later one was delivered, those stored after one from a clock an hour ahead, and one whose transaction
  commits last; `best-effort` counts drops; filters apply; a drain failing 24 h pauses with an event (fake clock).
- **A-H16-8** Agent series for a `stress-ng` container are within 10 % of the generator's load; 60-s aggregates equal a
  recomputation from the 10-s ring.
- **A-H16-9** `pg`, `metrics-prom` (Prometheus and VictoriaMetrics containers in CI) and `metrics-fake` pass the same
  store conformance suite (write, query, steps, roll-up, cardinality cap, delete workspace).
- **A-H16-10** With `ONE_OBSERVE_DATABASE_URL` set, the main database receives no metric writes (statement stats;
  control without the variable).
- **A-H16-11** Alert states follow decision 26 under the fake clock (pending, firing after `for`, hysteresis, flapping);
  a silence suppresses notices but not state; the scenario 3 alert reaches the fake channel within 6 minutes.
- **A-H16-12** Uptime kinds pass against fixtures; the majority rule holds; checks from One refuse private addresses
  (control: a node vantage reaches a private fixture).
- **A-H16-13** The scenario 6 sequence appears in order with allow-listed fields only (a planted field proves the filter).
- **A-H16-14** Traffic aggregates match the load generator within 1 %; paths are normalised; no full client address is
  stored in `anonymised` mode (storage scan; control in `full` mode).
- **A-H16-15** 400 series per node × 100 nodes per minute sustain on the seeded corpus with write p99 ≤ 500 ms; a 24 h
  query for one resource has p99 ≤ 200 ms.
- **A-H16-16** Every action is reachable from REST, CLI and MCP (the surface-parity test).
- **A-H16-17** Each engine family's `MetricProbe` (H14 fakes and `node-sandbox` Postgres under `pgbench`) yields its
  catalogue `db_*`/`kv_*` series every 30 s with `workspace`, `project`, `environment`, `resource` labels, using the
  read-only monitoring credential (a write attempt with it fails, control).
- **A-H16-18** A Postgres error and a slow query (capture on) appear as `runtime` records of the database resource,
  found by one project-wide search together with an app error line, and reach a drain filtered to that project.
- **A-H16-19** A metric export pushes every 60 s to `metrics-prom` remote-write and `drain-otlp` receivers in CI with
  the resource labels; a receiver outage resumes without duplicate minutes.

## 6. Not in this spec

Distributed tracing and APM (OTLP trace ingest: a later spec); public status pages (later); drains sent directly from
nodes (later); audit views and exports (H23); the program timeline (H02); bootstrap command logs (H04); resource status
and state reports (H01, H03, H05; shown live by H25); channels and routing (H17); restart and inspect actions on processes (H05, H10); slow-query and engine log
settings (H14); the VM serial log (H31); plan numbers (H24 owns them; this spec reads them); synthetic browser checks,
anomaly detection and error tracking (later).

## 7. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H16-1 | Hosting log bodies on the hosted installation | Stored: `ONE_LOGS_RETAIN_BODIES=hosting` (customers' runtime output, not project content); Zero records are metadata-only. |
| Q-H16-2 | A source-log follow and constitution IV | A read streamed as its own SSE response: bounded, ordered, never persisted, never on the hub; documented beside the console exception. |
| Q-H16-3 | Where the hosted installation keeps metrics | `pg` store in a separate database `ever_one_observe_<env>` with a 4-connection pool; switch to `metrics-prom` on Ever-managed capacity above 1 M active series. |
| Q-H16-4 | Retention per plan | Logs 14/30/90 days, 1-minute metrics 7/14/30 days, hourly metrics 400 days, events 90/90/365 days (H24 quotas). |
| Q-H16-5 | Client address mode default | `anonymised` (IPv4 /24, IPv6 /48). |
| Q-H16-6 | GeoIP | None bundled; the operator may supply an MMDB file. |
| Q-H16-7 | Uptime vantage points on the hosted installation | Probe workers on the fleet, plus Ever-managed nodes in two locations where the installation has them. |
| Q-H16-8 | Automatic checks on production routes | On, opt-out per resource. |
| Q-H16-9 | Default alert rules | The six of decision 28, routed by H17's default team rule. |
| Q-H16-10 | Query language | A small grammar of One's own; PromQL pass-through with `metrics-prom` is a later option. |
| Q-H16-11 | Tracing and APM | Not in H16: `drain-otlp` and app metrics cover the first need; H54 adds traces. |

## 8. Constitution check

I (`logs` extended, `observe` a plugin, stores and drains behind contracts with real and fake providers, no sibling
edges) ✓ · II (uPlot MIT; Prometheus/VictoriaMetrics reached over HTTP, Apache-2.0; no new copyleft link) ✓ · III (R79
kept, bodies only as the operator allows; no project content; addresses anonymised by default) ✓ · IV (alerts, events,
logs live; source follow never persisted, Q-H16-2) ✓ · V (A-H16-6, A-H16-15 on the seeded corpus) ✓ · VI ✓ · VII
(controls on every absence assertion) ✓ · VIII (Postgres only by default; TSDB optional) ✓ · IX (A-H16-16) ✓ · XI
(pages in the shell, kit charts) ✓ · XII ✓ · XIII (D-H0; the log rules of spec 001 unchanged) ✓.
