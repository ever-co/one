# Spec H54: Observability for apps — streams to any backend, traces and grouped errors, web analytics, a safe data browser, explainable builds and costs

**Parents:** [H16](../037-observability/spec.md) (logs, metrics, drains, exports, events: extended here, never
re-specified), [H11](../032-builds-registry/spec.md), [H14](../035-managed-databases/spec.md),
[H24](../045-billing-quotas/spec.md), [H40](../061-traffic-management/spec.md) (the director),
[H44](../065-bindings-app-primitives/spec.md) (`datapoints`), [H52](../073-ai-operator-agent-access/spec.md) (the
agent gate); the H54 row of the [README](../hosting/README.md).

---

## 1. What this adds

H16 tells an operator how nodes, containers and databases behave. H54 tells a **developer** how their app behaves,
and lets a team keep the tools it already has.

| Piece | Where |
|---|---|
| **Drains**: one object that sends logs, metrics, traces, events and analytics to a third party, with overrides per scope | new plugin `drains` (`p_drains`); contract `crates/contracts/telemetry` (`TelemetrySink`, slot `DrainLegs`); T2 crate `crates/drain-delivery`; providers `drain-otlp`, `drain-http`, `drain-syslog`, `drain-fake` (H16, grown), new `drain-objects` |
| **Live log stream** for platform builders | `logs` plugin (extended): `GET /v1/logs/stream` |
| **Traces**: an OTLP receiver per environment, edge spans, a store, a trace view | new plugin `traces` (`p_traces`); contract `crates/contracts/traces` (`TraceStore`); providers built-in `pg`, `traces-columnar`, `traces-fake`; agent module `telemetry` |
| **Error grouping** with releases and regressions | new plugin `errors` (`p_errors`) |
| **Profiles** (contract now, product in the last phase) | `crates/contracts/traces::profiles`; plugin `profiles` |
| **Web analytics and real-user speed** from the app's own domain | new plugin `webanalytics` (`p_webanalytics`); data in an H44 `dataset` |
| **Data browser and safe queries** for databases and H44 stores, also for agents | new plugin `databrowser` (`p_databrowser`); contract `crates/contracts/data-browser` (`DataDriver`); providers `browse-postgres`, `browse-mysql`, `browse-kv`, `browse-mongo`, `browse-columnar`, `browse-fake` |
| **Build transparency**: plan, generated build file, input diff, why rebuilt | new plugin `buildinfo` (`p_buildinfo`); slot `BuildRecords` in `crates/contracts/build` |
| **Cost insights**: cost over time, forecast, anomalies, hints | new plugin `costs` (`p_costs`) |
| **Tenant-facing metrics**: a query endpoint in the common open format, richer scraping, edge error codes in the app's log | `observe` and `logs` (extended); `crates/contracts/edge::errors` |

## 2. User scenarios

1. **Keep your vendor (P1).** A workspace drain sends logs, metrics and traces to the team's OTLP collector; project
   `shop` adds a syslog drain for audit events; `noisy-worker` is switched off in the workspace drain. A ten-minute
   collector outage loses nothing in `durable` mode and the drain page shows the lag. *Test:* local receivers count
   each record once; the worker's lines never arrive (control: its neighbour's do).
2. **Where did the time go? (P1).** A Zero app with tracing on and no code change shows one trace: edge → cache miss →
   wake 1.2 s → instance → two database calls; the response carries `X-Ever-Trace-Id`. *Test:* `node-sandbox`, an
   instrumented fixture app, a sleeping instance.
3. **A deploy introduced an error (P1).** Release `r42` throws a new exception: within two minutes its page says "1
   new issue" and the channel gets one notice, not a thousand; resolved, it returns in `r44` as `regressed`. *Test:* a
   fixture app with switchable faults; fake clock.
4. **Analytics without cookies (P2).** A site shows page views, referrers, countries, devices and p75 LCP per route
   and release; no cookie is set and no address is stored. *Test:* headless browser; a storage scan (control: the
   daily hash exists).
5. **Look at the data (P1).** A developer browses `orders` and runs a `SELECT`; a mistyped `DELETE` is refused; an
   agent reads 200 rows through MCP as data; every statement is audited. *Test:* sandbox PostgreSQL; refusal by each
   layer.
6. **Why did it rebuild? (P2).** The build log opens with the plan and the file behind each choice; the Build tab's
   diff against the previous deployment shows a changed base image digest. *Test:* two builds of one fixture.
7. **What will this cost? (P2).** The Cost tab shows cost per resource per day, a month-end forecast and a hint:
   "`api-staging` served no request for 9 days: let it sleep (about 11 USD/month)"; accepting opens a staged change.
   *Test:* seeded usage lines; forecast arithmetic against a fixture.
8. **Bring your own dashboard (P2).** A dashboard tool and an autoscaler read `rate(app_orders_total[5m])` from the
   query endpoint with an API key, for their own workspace only. *Test:* conformance on `pg` and `metrics-prom`; a
   foreign series is never returned (control row).

## 3. Decisions

### 3.1 Ownership and where data lives

1. **Seven new plugins and two extended ones; none depends on another.** `drains`, `traces`, `errors`,
   `webanalytics`, `databrowser`, `buildinfo`, `costs` (and `profiles` in the last phase) meet H16's `logs` and
   `observe` only through contracts and slots: `LogSinks`, `MetricsStores`, `LogDrains`, `MetricPushers` (H16) and
   the new `DrainLegs`, `TraceStores`, `DataDrivers`, `BuildRecords`. Ids: `drn_` drain, `iss_` issue, `sqy_` saved
   query, `dbs_` browser session, `bpl_` build record, `cht_` cost hint. No `token_prefixes`.
2. **Three places for three kinds of data.** (a) Telemetry *about* an app — spans, issues, profiles — is stored like
   H16's logs and metrics: in the observe database (`ONE_OBSERVE_DATABASE_URL`, else the main one), under H16's
   residency switch (decision 16). (b) Data the app's **visitors** produce — page views, events, vitals — lives in an
   H44 `dataset` on the environment's own capacity, never in One's database (H44 decision 2). (c) Rows read by the
   data browser are **never stored** anywhere by One.
3. **Nothing changes without them.** Each plugin can be off; H16's drains, exports and scraping work as written.

### 3.2 Drains

4. **A drain is one object for every signal.** `p_drains.drains`: `{ name, scope: workspace | project | environment |
   resource, signals[], sink { kind, config }, filters, sampling, mode: durable | best-effort, include_previews:
   false, route: control }`. A record goes to every enabled drain whose scope contains it. A narrower scope may
   **override** a broader drain for its own records: `off`, or another `sampling` (`p_drains.overrides`). This is the
   per-resource opt-out and the per-environment rate.
5. **Signals.**

   | Signal | Content | Leg owner (`DrainLegs` provider) |
   |---|---|---|
   | `logs` | H16 `LogEntry` of every source (`runtime`, `build`, `request`, `system`, `security`, `egress`) | `logs` (H16 decision 11's delivery; its `p_logs.drains` rows are the legs) |
   | `metrics` | H16's catalogue series and `app_*` series, every 60 s | `observe` (H16 decision 22's exports are the legs) |
   | `traces` | spans as received and edge spans (OTLP shape) | `traces` |
   | `events` | three families: `audit` (H23 audit entries), `security` (H41 events), `platform` (H16's timeline: deployments, builds, programs, alerts, scaling) | `drains` |
   | `analytics` | page views, custom events, vitals | `webanalytics` |

   `drains.create` with several signals writes one drain and one **leg** per signal through slot `DrainLegs`
   (`upsert_leg`, `remove_leg`, `leg_status`, `list_legs`). A drain or export created through H16's own actions is a
   leg without a parent and is listed as a single-signal drain: one list, no migration.
6. **Sinks.** `TelemetrySink` (`crates/contracts/telemetry`): `kind()`, `config_schema()`, `secret_fields()`,
   `signals()`, `send(SignalBatch, idempotency_key) → Sent | SinkError::{Transient { retry_after }, Permanent,
   Unauthorized, TooLarge}`, `test()`. H16's `LogDrain` and `MetricPusher` stay; an adapter makes every
   `TelemetrySink` one of each.

   | Sink | Transport and format | Signals |
   |---|---|---|
   | `drain-otlp` (H16, grown) | the open telemetry protocol over HTTP (protobuf or JSON, gzip) **and gRPC** (`tonic`, MIT); custom headers; events as log records with `event.name` | all |
   | `drain-http` (H16, grown) | HTTPS `POST` of gzip NDJSON, signed with Standard Webhooks headers; schemas `ever.log.v1`, `ever.metric.v1`, `ever.span.v1`, `ever.event.v1`, `ever.point.v1`, served under `/v1/drains/schema/…` | all |
   | `drain-syslog` (H16) | RFC 5424 over TLS (RFC 5425, octet counting), optional client certificate; structured data `[ever@<number> …]` (Q-H54-9) | `logs`, `events` |
   | `drain-objects` (new) | gzip NDJSON objects through the `storage` contract, key `<prefix>/<signal>/<yyyy>/<mm>/<dd>/<hh>/<ulid>.ndjson.gz`; one object per 5 minutes or 64 MiB | all (archives, audit) |
   | `drain-fake` (H16) | records batches; injects 429, 5xx, timeouts, slow readers | all |

| # | Decision |
|---|---|
| 7 | **Delivery is one crate** (`crates/drain-delivery`), used by every leg owner so all signals behave alike. Batches ≤ 1,000 records, ≤ 1 MiB or 2 s. Retries: 1 s doubling to 5 minutes with jitter; `Retry-After` is honoured. `durable`: a cursor over stored rows in the order they were stored, never by their own timestamps (H16 decision 11), at-least-once, in order per resource; when the cursor is more than `max_lag` (24 h) behind it skips ahead. `best-effort`: a bounded queue of 10,000 records fed from the ingest stream; the oldest is dropped. Traces, analytics and `platform` events are `durable` from their stores; `audit` and `security` events are always `durable`. |
| 8 | **Loss is counted, never silent.** `p_drains.loss { drain, signal, from, to, records, reason: queue_full \| lag_skip \| too_large \| sampled_quota \| residency }`. When delivery resumes the sink first receives one in-band record `ever.loss.v1` with the same numbers. Series `drain_sent_total`, `drain_dropped_total{reason}`, `drain_lag_seconds`, `drain_batch_ms` join H16's catalogue. |
| 9 | **Health.** `healthy` → `degraded` (retrying for 5 minutes) → `failing` (1 hour; event `drain.failing`) → `paused` (24 hours, H16's rule; `drain.paused`); `drain.recovered` resolves both. A paused drain keeps its cursor for 7 days. The drain page shows state, lag, the last error (status and first 512 bytes) and loss rows. |
| 10 | **Filters and sampling.** Filters: H16's (projects, environments, resources, sources, minimum level) plus `q` and `exclude_q` (H16 grammar, metadata terms), series name globs for metrics, categories for events. Sampling: logs by a rate decided by a hash of the record id, never applied to `warn` and above unless `sample_errors`; traces by whole trace (hash of the trace id), errors always kept; metrics and events are never sampled. |
| 11 | **Destinations and secrets.** A secret field is an H09 reference (`${{ secrets.NAME }}`, resolved at send time, so rotation needs no edit) or an inline value sealed with `ONE_SEAL_KEYS` (AAD `drain:<id>`); no surface returns it. Endpoints go through `crates/outbound::public`; a self-hoster may allow private ranges with `drains.private_hosts` (operator setting, default empty). |
| 12 | **Test delivery.** `drains.test` sends one synthetic record per signal marked `ever.test = true` and returns per signal: status, latency, the peer certificate subject and the first 512 bytes of an error body. |
| 13 | **Limits.** Drains per workspace 2 / 20 / 200 (H24 quota `drains.count`); 8 per scope; batch body ≤ 4 MiB. Drained bytes are not a meter (Q-H54-8). `route: node` (the agent sends straight to the sink, for `best-effort` logs and traces over `drain-otlp`) is accepted by the schema and built in the last phase. |
| 14 | **A live log stream for builders.** `GET /v1/logs/stream?scope=…&q=…&tenant=…&group=…&cursor=…` (SSE; NDJSON with `Accept: application/x-ndjson`), permission `logs:stream`. **Stored mode** (bodies stored): a tail over `p_logs.lines` by keyset cursor in the order lines are stored (the drains' cursor, H16 decision 11) every second; it resumes from `cursor`, works on any One replica and delivers at least once. `group=<name>` shares one cursor among its subscribers (`p_logs.stream_groups`, a 30-second lease per member), so two shippers give high availability without duplicates. **Live mode** (bodies not stored): a fan-in of H16's source follows for at most 200 replicas, no history, no groups. `tenant=<ref>` filters on label `ever.tenant` (H20, H51): the seam a vendor uses to show each of its customers their own logs. Limits: 20 streams per workspace, 5,000 lines/s per stream, a slow reader is dropped with its cursor in the last frame. |

### 3.3 Traces

15. **An OTLP receiver per environment, inside the agent.** Module `telemetry` of the agent binary listens on every
    environment network at `ever-otel:4318` (HTTP: protobuf and JSON) and `ever-otel:4317` (gRPC). On clusters H07's
    in-cluster agent serves `ever-otel.<namespace>`. Code outside One's networks uses `POST /v1/traces/otlp/v1/traces`.
    All three need the environment's **ingest token** (`p_traces.ingest_tokens`, stored hashed, pushed to nodes as a
    hash in `telemetry.apply`). The receiver stamps `ever.workspace|project|environment|resource|process|replica|
    release` from the caller's address on the environment network, so an app cannot claim another resource. Spans go
    to One in `SpanBatch` frames on the link (≤ 1,000 spans, ≤ 512 KiB or 2 s; a 32 MiB disk ring while offline).
    The same receiver accepts OTLP **logs** (→ `LogEntry`, source `runtime`) and **metrics** (→ `app_*` series under
    decision 51's cap). Limits: 1,000 spans per 10 s per replica, 128 attributes, events and links per span, values
    cut at 4 KiB, a span ≤ 64 KiB; excess is dropped and counted (`trace_spans_dropped_total{reason}`).
16. **Storage and residency.** Contract `TraceStore`: `write(batch)`, `get(trace_id)`, `search(TraceQuery)`,
    `names(scope)`, `drop_before(day)`, `delete_workspace`; slot `TraceStores`, one active.

    | Provider | Store | Use |
    |---|---|---|
    | `pg` (built into `traces`) | `p_traces.spans`, daily partitions in the observe database, binary `COPY`, attributes as JSONB | default; needs no new process (constitution VIII) |
    | `traces-columnar` | a ClickHouse server (Apache-2.0), operated as a separate program over HTTP; the engine H44 already names for datasets | above about 500 spans/s |
    | `traces-fake` | memory | tests, conformance |

    A trace backend under a copyleft licence is not bundled; a team that runs one reaches it through a drain.
    **Retention** 3 / 14 / 30 days by plan (installation cap 90); partitions are dropped, never deleted by row.
    **Residency:** attributes are stored only when H16's `ONE_LOGS_RETAIN_BODIES` allows hosting bodies. Otherwise a
    span keeps ids, name, kind, status, timing and an allow-list (`http.request.method`, `http.response.status_code`,
    `http.route`, `db.system.name`, `rpc.system.name`, `server.address`, `exception.type`, `ever.*`). In every mode
    `db.query.text` is stored as its normalised form (literals become `?`) and H09's redaction runs on values.

| # | Decision |
|---|---|
| 17 | **Zero configuration.** With tracing on, H09 sets these variables unless the user set them: `OTEL_EXPORTER_OTLP_ENDPOINT=http://ever-otel:4318`, `OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf`, `OTEL_EXPORTER_OTLP_HEADERS=authorization=Bearer <token>`, `OTEL_SERVICE_NAME=<resource>`, `OTEL_RESOURCE_ATTRIBUTES` (project, environment, release), `OTEL_TRACES_SAMPLER=parentbased_traceidratio` with the environment's rate, and `EVER_ONE_OTLP_ENDPOINT`, `EVER_ONE_OTLP_TOKEN`. An app with any OpenTelemetry SDK exports with no further setting. **An Ever Zero app and every framework whose adapter H42 ships start the SDK themselves** when `EVER_ONE_OTLP_ENDPOINT` is set (H42 preset field `telemetry.instrument`; Zero requirement Z6 in §11). H43's runtime emits one span per sampled invocation and per subrequest from its summary. Switch: `traces { enabled, rate, slow_ms, trust_incoming }` per environment, override per resource; default on, rate 0.1 in production and 1.0 elsewhere (Q-H54-2). |
| 18 | **The edge starts the trace.** Edge capability `trace_context` (additive): the provider creates a W3C `traceparent` when none is trusted, forwards it upstream, writes `trace_id`, `span_id` and `sampled` into the access line, and returns `X-Ever-Trace-Id` on sampled requests. **Sampling is a pure function of the trace id** (`hash(trace_id) < rate`), so edge, agent and SDKs agree without talking. A request is always sampled when it carries a valid **trace token** (`X-Ever-Trace: <token>`, Ed25519, ≤ 1 h, minted by `traces.session.mint`: the session trace of H57's toolbar and of `ever-one trace curl`). A `traceparent` from the public is continued only with `trust_incoming: true`; otherwise it becomes a span link. |
| 19 | **Edge spans are built by the agent from access lines** (it already tails them, H16 decision 21): root `edge` (server; method, route, status, bytes, country through H41's `geo` contract, `ever.cache` = H39's word, `ever.release`, `ever.track`) and children from new timing fields of the line: `director` (rules, access, middleware), `cache`, `wake` (H38's hold), `upstream` (connect, first byte, body; the instance or function). Requests that fail (`status ≥ 500`) or exceed `slow_ms` (2,000) keep their edge spans even when unsampled; such a trace is marked `partial`. |
| 20 | **Quota without cliffs.** Spans per month 1 M / 50 M / 1 B (H24 quota `traces.spans`, not a meter). The `traces.budget` schedule compares each day's use with the daily share: at 80 % the effective rate halves, again at 90 % (event `traces.sampling_reduced`, once a day); failed and slow traces keep a reserve of 10 %. The rate in force is shown on every trace page ("sampled at 2.5 %"). |
| 21 | **Search and view.** `traces.search` uses H16's grammar with `service:`, `name:`, `status:error`, `duration>=500ms`, `trace:<id>`, `release:`, `attr.<key>:<value>`; ≤ 500 traces per page, a duration histogram. The trace page: a waterfall, span details, the **logs of the trace** (`LogEntry` gains optional `traceId`, `spanId`; the agent reads `trace_id`/`traceId`/`span_id` from JSON lines and H43 summaries), links to the deployment and the issue. **Compare:** p50 and p95 per span name between two releases (H40's candidate against stable). Derived series for the 50 busiest span names per resource — `span_duration_ms{name,q}`, `span_errors_rate{name}` — join H16's catalogue, so alert rules work on them. |

### 3.4 Errors

| # | Decision |
|---|---|
| 22 | **What counts as an error event:** a span event `exception`; a `LogEntry` of level `error` or above that carries a stack trace (H16 decision 3's folded record) or a JSON `error`/`exception` object; an uncaught error of an H43 invocation; a browser error from decision 30's script when `errors: true`. Info-level lines are never issues. |
| 23 | **Fingerprint.** `ever.fingerprint` attribute when the app sets one; else SHA-256 of the exception type and the top five **in-app** frames (function and module; line numbers, hashes in file names and addresses removed; frames of runtimes and package directories skipped); without a stack, the type and the message with numbers, UUIDs, hex strings, quoted strings and addresses replaced by placeholders. Parsers: JavaScript, Python, Go, Java, Ruby, PHP, Rust, .NET (fixtures per runtime); unknown formats fall back to the message rule. |
| 24 | **Issues.** `p_errors.issues`: fingerprint, title, culprit, `first_seen`, `last_seen`, `first_release`, `last_release`, counts per hour and per release, up to 10 sample events (redacted like logs; under metadata-only residency a sample keeps type and frames, not the message), `status: open \| resolved \| ignored \| regressed`, assignee. `resolve` records `resolved_in` (the newest release then live); the fingerprint seen in a **newer** release reopens it as `regressed`. `ignore` takes `until: forever \| <time> \| <count>`. Issues merge and split by hand. |
| 25 | **Tied to releases.** A release's page (H10) and H40's split panel list issues **new in** that release and **regressed** in it, with error rates beside the stable release. Events `error.new` (first event of a new issue, naming the release and deployment), `error.regressed`, `error.spike` (hourly count above 5× the trailing 24-hour mean and ≥ 20) go to H17 (category `errors`). H40 may name `new_issues` as a ramp abort metric (§11). "Fix with an agent" starts an H52 run with the issue as data. Source maps: a build output may carry `sourcemaps/` (H42); they are kept private per release and used to show original frames (last phase). |
| 26 | **Profiles: contract now, product last.** `ProfileStore` (`write`, `query(labels, range)`, `get`), ingest `POST /v1/traces/profiles` (pprof, gzip; labels `resource`, `release`, `type`, optional `trace_id`), profile bodies as objects through the `storage` contract with an index in `p_traces.profiles`, retention 3 / 7 / 14 days. On-demand capture `profiles.capture { resource, seconds ≤ 60 }` reads a runtime's own profiler endpoint declared as `Process.profiling { port, path }` (H01, additive). Views: flame graph, diff between two releases. No host-wide sampler in v1 (Q-H54-5). |

### 3.5 Web analytics and real-user speed

| # | Decision |
|---|---|
| 27 | **Opt-in, first party.** `webanalytics { enabled: false, vitals: true, errors: false, honour_gpc: true, query_keys: ["utm_*"], sample: 1.0 }` per project and environment. The edge serves `GET /_ever/a.js` (≤ 2 KiB compressed, no dependency, cached with an ETag) and accepts `POST /_ever/a` (`sendBeacon`, ≤ 4 KiB) **on the app's own hosts**, routed to the agent's `telemetry` module. No third-party domain, so no consent banner is forced by the tool itself and blockers of third-party trackers do not apply. |
| 28 | **What is and is not stored.** No cookie, no browser storage, no device fingerprint API. A visitor is counted by a **daily hash**: SHA-256 of a salt that changes every day and is destroyed after 48 hours, the site id, the anonymised address (H16 decision 21) and the browser family; it cannot join two days or two sites. Stored per point: time, site, path (H16's `:id` normalisation, or the route pattern the framework gives), allow-listed query keys, referrer host, country (H41's `geo` contract; empty without a reader), device class, browser and system family, viewport bucket, the daily hash, release. Never stored: the address, the full user agent, the full referrer, other query strings. `Sec-GPC: 1` or `DNT: 1` drops the point (default). Bots (H41's classifier) are left out. |
| 29 | **Where it lives.** Points go to system `dataset` resource `web` (label `ever.system=webanalytics`) of the environment, created on first use on H44's engine (`columnar`, else `postgres`), indexes `pageview`, `event`, `vital`. `p_webanalytics` holds settings and saved reports only. `webanalytics.query` builds `datapoints.query` calls: visitors, views, bounce, top pages, referrers, countries, devices, events by property, each by time bucket and release. Retention 1 / 12 / 24 months by plan (dataset partitions). A project can export or delete its dataset as any resource (H01). |
| 30 | **Real-user speed.** The same script records LCP, INP, CLS, FCP and TTFB with `PerformanceObserver` and sends them once when the page is hidden. Reports give p75 per route, release, device class and country, with the usual thresholds (LCP 2.5 s / 4 s, INP 200 / 500 ms, CLS 0.1 / 0.25, FCP 1.8 / 3 s, TTFB 0.8 / 1.8 s). The **release** is stamped by the edge at collection from the release that served the page (H39's pin, H40's track), never by the script. `vitals.regressed` fires when a release's p75 is more than 20 % worse than the previous release's on at least 200 samples; the deployment page shows it. |
| 31 | **Custom events.** `window.ever.track(name, props)` in the page; server side `POST /v1/webanalytics/events` with the environment token, or H44's `analytics` binding. Name ≤ 64 characters, ≤ 8 properties (strings ≤ 64, numbers, booleans), ≤ 200 distinct names per site; excess names fold into `(other)`. |
| 32 | **No code for sites.** Director response stage **`inject`** (new, contributed through H40's `EdgeParts`; H57's toolbar reuses it): on `200` `text/html` responses it inserts one fragment before the first `</head>` found in the first 64 KiB, streaming. It is on by default for H42 build outputs (kind `site`) and Zero apps when analytics is enabled; other kinds set `webanalytics.inject: true` or add the tag by hand. **Content security policy:** a nonce in the response's `script-src` is copied onto the tag; otherwise `'self'` must allow it; otherwise nothing is injected and `inject_skipped_total{reason="csp"}` and a console hint say so. Targets without capability key `html_inject` only take the hand-written tag. |
| 33 | **Quotas.** Points per month 50,000 / 1 M / 20 M (H24 quota `webanalytics.points`, price zero). Above the quota points are sampled and carry a `weight`, so totals stay estimates and every report is labelled "sampled". |

### 3.6 Data browser and safe queries

| # | Decision |
|---|---|
| 34 | **Path and credentials.** `databrowser` opens a session (`dbs_…`, 15 minutes idle) to a `database` resource (H14) through the agent link (`tcp.open`, H18) or the in-cluster agent: the database needs no public endpoint. It signs in with an **ephemeral credential** from H14 (`purpose: browser`, role kind `ro`, 15 minutes, renewed while the session is open), created and held server side. No surface, log, event or audit row ever carries a credential or a connection string. With an H29 read replica present, reads go to it. |
| 35 | **Drivers.** `DataDriver`: `capabilities()`, `tree()` (schemas, tables or collections, columns, indexes, sizes, row estimates), `rows(table, filter, sort, page)`, `query(statement, params, limits)`, `explain(statement)`, `write(statement)` (default `Unsupported`). `browse-postgres` (`tokio-postgres`), `browse-mysql` (`mysql_async`; MySQL and MariaDB), `browse-kv` (`fred`; key scan by pattern, typed values, TTL), `browse-mongo` (the `mongodb` driver, Apache-2.0; `find` and read-only `aggregate`, `$out` and `$merge` refused), `browse-columnar` (HTTP), `browse-fake`. H44 stores are browsed through slot `StoreBrowsers`, filled by each primitive: `kv` keys and values, `queue` peek without acknowledging, `blob` listing and metadata, `vector` describe and sample, `dataset` structured queries. |
| 36 | **The editor.** One statement per run; parameters; keyset paging in the rows grid; `explain` shows the plan without running it (`ANALYZE` only for a statement the classifier calls read-only, inside a read-only transaction). Saved queries (`p_databrowser.saved_queries`: project scope, personal or shared, parameters, description) and a history of statement fingerprints. Export CSV or NDJSON up to 100,000 rows, streamed. |
| 37 | **Read-only by default, in three layers:** the `ro` role; a read-only transaction (`default_transaction_read_only` and its equivalents); a statement classifier (`sqlparser`, Apache-2.0) that refuses more than one statement, anything but `SELECT`, `SHOW`, `EXPLAIN`, `WITH … SELECT`, and functions or clauses that read files, call programs, change roles or reach other servers. Limits per run: 1,000 rows, 5 MiB, 15 s (`statement_timeout`), 4 sessions per workspace by default (H24 quota). |
| 38 | **Write mode** is a separate permission (`databrowser:write`), asked per session, with an `app`-kind ephemeral credential, one statement at a time, a row-count preview (the statement runs in a transaction and shows "would change N rows" before commit). On a protected environment (H23) it needs an approval (`ActionApprovals` action `databrowser.write`). Agents never get it. |
| 39 | **Production safeguards.** `databrowser:read` is its own token: the `developer` preset holds it outside protected environments; a protected environment needs an explicit binding. Columns whose name matches `masking.patterns` (default `password`, `secret`, `token`, `api_key`, `ssn`, `card`) show `•••` unless the reader holds `databrowser:unmask`. A banner names the environment and the role in use. |
| 40 | **Audit of every query.** Session open and close, each statement, each export and each write are `crates/audit` entries with H23's scope and source: statement **fingerprint** (literals removed) and hash by default, the full text with `databrowser.audit_statements: full` (workspace setting), row count, duration, refusal reason. Result rows are never logged. |
| 41 | **The read-only query tool for agents.** Actions `databrowser.tree\|query\|explain\|saved_run` are class `read` with sensitivity `data`: H52's gate allows them only under a grant that names the database (never by the `read-only` preset alone). For `Principal::Agent`: always read-only, 200 rows, 64 KiB of text, masked columns always masked, the result returned as data marked untrusted (constitution IX), every call audited with the agent's id. |

### 3.7 Build transparency

| # | Decision |
|---|---|
| 42 | **The plan is printed before the build.** H11's `BuildPlan` gains `reasons[] { key, value, source: "<file>:<line>" \| override \| default }` (additive). The build log opens with a plan block: strategy, detector version, base images with digests, install, build and start commands, port, each with the file that decided it. `ever-one build detect --explain` prints the same offline. |
| 43 | **A record per deployment.** Slot `BuildRecords` (`record(BuildRecord)`; no provider → nothing kept), called by `builds.run`'s `record` step. `p_buildinfo.records`: the plan, the generated build file and ignore file (or the framework output's `config.json`), detected settings, base image digests, builder image and version, toolchain versions, the commit and a tree hash of the watched paths, lockfile hashes, build argument and variable **names** with a SHA-256 of each value (never a value), per-step cache hit or miss and duration, the fingerprint and its parts. Kept as long as the deployment row (H10); content above 256 KiB goes to the `storage` contract. |
| 44 | **Diff of inputs.** `buildinfo.diff { a, b }`: commit range, changed watched files, base image digests, the build file (unified diff), variable names whose value hash differs, toolchain and lockfile changes, detector version, cache result per step, duration per step. |
| 45 | **Why was this rebuilt?** `buildinfo.why { deployment }` answers in order: the trigger (H10); which fingerprint parts differ from the previous build; the first step whose cache missed and the input that caused it; or "forced". For a deployment that did **not** build: "fingerprint reused from …" or "no watched path changed". |

### 3.8 Cost and usage insights

| # | Decision |
|---|---|
| 46 | **Sources.** H24's usage lines per resource and day through read slot `UsageReads` (§11) and the rate card. On an installation without prices: `costs.rates` (operator: a monthly amount per node or pool) split over resources by requested CPU-hours and memory-hours, half each. On attached clusters: an OpenCost API (Apache-2.0) when one answers, else an estimate from H27's price catalogues. Amounts are estimates and say so; statements are H24's. |
| 47 | **Views.** Cost per day by resource, environment, project, label and `tenant_ref`, split into compute, storage, transfer, builds, functions and inference; top movers week over week. A daily series `cost_micro_usd` joins H16's catalogue so a dashboard panel can show spend beside traffic. |
| 48 | **Forecast and anomalies.** Month-end per scope = month to date + a linear trend over the last 14 daily totals (at least 3), with a ±1 σ band. Program `costs.scan` (daily; hourly for open spans) raises `cost.anomaly` when a resource's day is more than 3 σ above its 14-day baseline and the difference is at least 20 % and 5 USD; the notice names the meter and the nearest cause from H16's events (a scale-out, a deploy, a new resource). `cost.forecast_over_budget` fires when a project's forecast crosses its H24 budget. **Budgets and caps stay H24's**: `costs` alerts and never stops anything. |
| 49 | **Hints** (`p_costs.hints`): idle (no edge request and p95 CPU < 2 % for 7 days → "let it sleep", H38), oversized (p95 memory < 35 % of the limit and p95 CPU < 20 % for 14 days → a smaller size), unattached volumes older than 7 days, databases with no connection for 14 days, previews past their lifetime, tagged tracks nobody opened. Each has an estimated monthly saving and one action: **a staged change set** (H48/H52), never applied by itself. Dismiss or snooze 30 days. |

### 3.9 Tenant-facing metrics

50. **A query endpoint in the common open metrics format.** `/v1/observe/prom/api/v1/{query, query_range, series,
    labels, label/{name}/values, metadata}` and `/v1/observe/prom/federate`; API key with `observe:read`. The query
    is parsed (`promql-parser`, Apache-2.0) and **every selector gets the caller's scope as label matchers**
    (workspace always; project, environment, resource from the key's bindings). With `metrics-prom` it is then
    passed to the store. With the `pg` store One evaluates a documented subset: selectors, `rate`, `irate`,
    `increase`, `delta`, `*_over_time`, `sum|avg|min|max|count` with `by`/`without`, `topk`, `bottomk`,
    `histogram_quantile`, arithmetic and comparison with scalars, at 60-second resolution; anything else answers
    `422` with `errorType: "unsupported"`. Limits: 30 s, 11,000 points, 5 running queries per key. H38's `metric`
    scaler and a cluster autoscaler can read it.
51. **Scraping, grown.** H16 decision 16 stays. Additions: `Process.metrics` may be a list (≤ 4 endpoints), `interval`
    15–300 s, OpenMetrics and classic histograms (`_bucket`, `_sum`, `_count` kept), `keep[]` and `drop[]` name globs,
    and the series cap by plan: 200 / 2,000 / 20,000 per process.
52. **Edge error reasons in the app's own log.** When the edge answers instead of the app, the agent writes one
    `system` record on the **resource** with a stable code, and the response carries `X-Ever-Error: <code>`:

    | Family | Codes |
    |---|---|
    | `EU` upstream | `EU01` connection refused · `EU02` connect timeout · `EU03` reset before headers · `EU04` response timeout · `EU05` invalid response · `EU06` no healthy instance |
    | `EW` wake | `EW01` wake timed out · `EW02` wake refused (paused or over limit) |
    | `ER` routing | `ER01` no route for host · `ER02` release not servable · `ER03` director unavailable |
    | `ET` TLS | `ET01` no certificate yet · `ET02` upstream TLS failure |
    | `EL` limits | `EL01` concurrency limit · `EL02` request too large · `EL03` rate limited by a route limit |

    At most 60 records per minute per resource, then one count record. `ever-one explain <code>` and a docs page per
    code say what to check. Denials by H41's rules are not here: they are its security log.

### 3.10 Surfaces (constitution IX)

| # | Decision |
|---|---|
| 53 | **Permissions:** `drains:read\|manage`, `logs:stream`, `traces:read\|manage`, `errors:read\|write`, `webanalytics:read\|manage`, `databrowser:read\|write\|unmask\|manage`, `buildinfo:read`, `costs:read\|manage`. Viewers hold the `:read` tokens except `databrowser:read` (decision 39). |
| 54 | **Actions**, each on REST, CLI, MCP and console: `drains.list\|get\|create\|update\|delete\|test\|pause\|resume\|overrides.set`; `logs.stream`; `traces.search\|get\|compare\|settings.get\|settings.set\|session.mint\|tokens.rotate`; `errors.list\|get\|resolve\|ignore\|reopen\|assign\|merge\|split`; `profiles.capture\|list\|get` (last phase); `webanalytics.query\|vitals\|events.list\|settings.get\|settings.set`; `databrowser.tree\|rows\|query\|explain\|export\|write\|saved.list\|saved.save\|saved.delete\|saved_run`; `buildinfo.get\|diff\|why`; `costs.get\|forecast\|anomalies\|hints.list\|hints.apply\|hints.dismiss\|rates.set`; `observe.prom.query` (the endpoint of decision 50). REST under `/v1/<plugin id>/…`. CLI: `ever-one drains …`, `ever-one logs stream`, `ever-one traces\|trace curl`, `ever-one errors …`, `ever-one analytics …`, `ever-one db browse\|query\|explain` (prints rows; `db shell` stays H18's), `ever-one build why\|diff`, `ever-one costs …`, `ever-one explain <code>`. Topics `drains:<workspace>`, `errors:<workspace>`, `costs:<workspace>` carry allow-listed fields; spans and rows never go through the hub. |

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/telemetry` | T1 | new: `TelemetrySink`, `SignalBatch`, `DrainLegs`, schemas, conformance scenarios |
| `crates/contracts/traces` | T1 | new: span types, `TraceStore`, `TraceStores`, `TraceQuery`, `ProfileStore`, conformance |
| `crates/contracts/data-browser` | T1 | new: `DataDriver`, `DataDrivers`, `StoreBrowsers`, limits, classifier trait, conformance |
| `crates/contracts/{logs,metrics,edge,build,node-proto}` | T1 | additive: `LogEntry.traceId|spanId`; series; `trace_context`, access-line timings, `errors` table, stage `inject`; `BuildPlan.reasons`, `BuildRecords`; `SpanBatch`, `telemetry.apply`, `profile.capture` |
| `crates/drain-delivery` | T2 | new: cursors, batching, retry, loss accounting, health |
| `crates/plugins/{drains,traces,errors,webanalytics,databrowser,buildinfo,costs}` | T4 | new plugins (schemas `p_<id>`) |
| `crates/plugins/{drain-objects,traces-columnar,traces-fake,browse-*}` | T4 | new providers |
| `crates/plugins/{logs,observe,drain-otlp,drain-http,drain-syslog,drain-fake}` | T4 | `DrainLegs` providers; stream; prom endpoint; scraping; new signals |
| `crates/runner-agent` (agent), `ever-one director` | — | module `telemetry` (receiver, edge spans, collector, script); stages `telemetry` and `inject` |
| `packages/plugins/{drains,traces,errors,webanalytics,databrowser,buildinfo,costs}` | — | pages and tabs of §5 |

## 5. Surfaces

Resource page tabs (H25 order): **Traces** 32, **Errors** 34, **Analytics** 42 (sites), **Data** 55 (databases and
stores), **Build** inside a deployment, **Cost** 60. Project pages: Errors, Analytics, Cost. Workspace: Observability →
Drains (state, lag, loss), Traces settings; Billing & usage links to Cost. Every list is keyset-paginated; every
estimate is labelled; every page with sampled data says the rate.

## 6. Acceptance criteria

- **A-H54-1** With all H54 plugins off, every H16 test passes unchanged; a drain made by `logs.drains.create` is
  listed by `drains.list` as a single-signal drain.
- **A-H54-2** One drain with four signals delivers each exactly as its schema says to `drain-otlp` (HTTP and gRPC),
  `drain-http` (signature verified), `drain-syslog` (TLS) and `drain-objects`; the sink conformance suite passes on
  each and on `drain-fake`.
- **A-H54-3** Overrides: a resource set `off` in a workspace drain sends nothing (control: its neighbour does); an
  environment rate of 0.1 delivers 10 % ± 2 % of info lines and every warn line.
- **A-H54-4** Durable delivery survives a 10-minute receiver outage and a worker kill with no gap and no duplicate
  beyond the last batch; a `best-effort` overflow and a `lag_skip` each write a loss row and one in-band loss record.
- **A-H54-5** Health follows decision 9 under the fake clock; a secret reference is resolved at send time, rotates
  without an edit, and never appears in any response, log or audit row (planted value).
- **A-H54-6** The log stream resumes from a cursor after a disconnect without a gap; two subscribers of one group
  receive disjoint sets that cover everything; `tenant=a` never yields a line labelled `b` (control).
- **A-H54-7** An app using a stock OpenTelemetry SDK with only the injected variables produces a trace joined to its
  edge span; a span that claims another resource is stamped with the caller's; a wrong token is refused.
- **A-H54-8** Edge spans match the access line's timings; a 5xx or slow request keeps its edge spans when unsampled;
  a forged trace token and an untrusted `traceparent` do not force sampling (control: a valid token does).
- **A-H54-9** `pg`, `traces-columnar` (a ClickHouse container in CI) and `traces-fake` pass one store conformance
  suite; retention drops whole partitions; with residency off no attribute outside the allow-list is stored and
  `db.query.text` holds no literal (planted values).
- **A-H54-10** A one-node install ingests 200 spans/s for 10 minutes with agent memory growth ≤ 64 MiB and One write
  p99 ≤ 500 ms; over quota, the rate halves and the reserve keeps failed traces.
- **A-H54-11** Fingerprints: the fixture set of eight runtimes groups the same fault across line-number and message
  changes and separates different faults; resolve → the same fingerprint in a newer release is `regressed`.
- **A-H54-12** Scenario 3 end to end: one `error.new` notice for 1,000 events; the deployment page lists the issue.
- **A-H54-13** Analytics: no `Set-Cookie`, no storage write and no third-party request in a headless browser; no
  address in any store; a visitor's hash differs on the next day; `Sec-GPC: 1` stores nothing (control without it).
- **A-H54-14** Vitals from the fixture page are within 10 % of the browser's own trace; the release label follows the
  release that served the page across a split; `vitals.regressed` fires on a seeded regression.
- **A-H54-15** `inject` adds the tag once before `</head>`, copies a nonce, skips a policy that forbids it (counted),
  never touches non-HTML or non-200 responses, and adds ≤ 0.3 ms at p99 at 2,000 requests/s.
- **A-H54-16** The data browser reaches a database with no public endpoint; each of the three read-only layers alone
  refuses a write (two layers disabled in turn); limits cut rows, bytes and time; masked columns stay masked.
- **A-H54-17** No credential or connection string appears in any response, event, log or audit row (planted
  password); every statement has an audit row with a fingerprint; results appear in none.
- **A-H54-18** An agent token without a grant naming the database is refused; with it, the tool returns ≤ 200 rows as
  data; write mode is refused for agents and needs an approval on a protected environment.
- **A-H54-19** The build log starts with the plan and a source per decision; `buildinfo.diff` names a changed base
  image digest; `buildinfo.why` names the fingerprint part that changed and, for a skipped build, the reuse.
- **A-H54-20** Cost per resource sums to H24's usage lines for the period; forecast and anomaly arithmetic match the
  fixtures; an idle hint opens a change set and applies nothing by itself.
- **A-H54-21** The query endpoint passes the open-format compliance cases of the documented subset on `pg` and all
  cases on `metrics-prom`; a query never returns another workspace's series (control row); unsupported → `422`.
- **A-H54-22** Each edge error code is produced by its fixture, written once on the right resource and returned in
  `X-Ever-Error`; the per-minute cap holds.
- **A-H54-23** Every action answers on REST, CLI and MCP; events carry allow-listed fields only (planted field).

## 8. Not in this spec

Log and metric collection, retention, dashboards, alert rules, uptime checks and the events timeline (H16); the
notification channels (H17); the terminal and `db shell` (H18); engines, roles and slow-query capture (H14); audit
storage and exports (H23); meters, prices, budgets, caps and statements (H24); the detector and the build itself
(H11); security events and their rules (H41); the `datapoints` and `appflags` stores (H44); feature-flag and layout
tools on a page, session tracing's button (H57); support bundles (H48); the operator that explains a failure (H52);
synthetic browser checks, public status pages, query notebooks and a service map (later).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H54-1 | The drain object over H16's two tables | One object in `drains`; H16's rows are its legs through `DrainLegs`; nothing migrates. |
| Q-H54-2 | Tracing by default | On: 10 % in production, 100 % elsewhere, under the span quota; off per environment or resource. |
| Q-H54-3 | Trace store | Postgres partitions by default; ClickHouse (Apache-2.0) as an operated option; no copyleft backend bundled. |
| Q-H54-4 | Automatic instrumentation from the host (kernel probes) | Not in v1: frameworks through H42's adapters; a probe add-on would be an operated program. |
| Q-H54-5 | A host-wide continuous profiler | None: push and on-demand capture only; samplers with copyleft kernel parts would be operated add-ons. |
| Q-H54-6 | Web analytics: a catalog service or built in | Built in, on H44's dataset; a catalog analytics app stays possible. |
| Q-H54-7 | Writes from the data browser | Allowed behind their own permission, per session, with a preview; approval on protected environments; never agents. |
| Q-H54-8 | Billing of drained bytes | No meter; on Ever cloud they count as ordinary `EgressBytes` at cost (H24). |
| Q-H54-9 | The enterprise number in syslog's structured-data id | `ever@32473` (the documentation number) by default; configurable per drain. |
| Q-H54-10 | Anomaly alerts on metric baselines (no hand-written threshold) | Not in H54, which ships error and cost anomalies only; they fit H16's rule engine as kind `baseline`. |
| Q-H54-11 | Audit of statements: text or fingerprint | Fingerprint and hash; full text is a workspace setting. |
| Q-H54-12 | Cost on self-hosted installs with no prices | Quantities always; amounts only after the operator sets `costs.rates`. |

## 10. Constitution check

I (plugins only; `TelemetrySink`, `TraceStore`, `DataDriver` are contracts with real providers and a fake; `DrainLegs`,
`BuildRecords`, `StoreBrowsers`, `UsageReads` are slots; no sibling edge) ✓ · II (`tonic`, `prost`, `sqlparser`,
`promql-parser`, `tokio-postgres`, `mysql_async`, `fred`, `mongodb`: MIT or Apache-2.0; ClickHouse and OpenCost
operated over HTTP, Apache-2.0) ✓ · III (visitor data on the environment's capacity; residency switch on spans and
samples; no credential, row or address stored; quotas, no new meter) ✓ · IV (states through the outbox; spans, rows
and log streams never on the hub, as H16 Q-H16-2) ✓ · V (A-H54-10, A-H54-15) ✓ · VI ✓ · VII (a control for every
absence) ✓ · VIII (Postgres only by default; every piece works on one node with no service of ours) ✓ · IX (decision
54; rows reach agents as data) ✓ · X (H16's drains and exports keep working) ✓ · XII (estimates, sampling and loss
are stated on the page) ✓ · XIII (D-H0) ✓.

## 11. Additions to other specs

| Spec | Added |
|---|---|
| H01 | `Process.metrics` as a list with `interval`, `keep[]`, `drop[]`; `Process.profiling { port, path }` |
| H03, H04, H05 | capability keys `otlp`, `html_inject`; agent module `telemetry`; `SpanBatch` frames; commands `telemetry.apply`, `profile.capture`; the `ever-otel` name on environment networks |
| H06 | capability `trace_context`; access-line fields `trace_id`, `span_id`, `sampled`, `t_director_ms`, `t_cache_ms`, `t_wake_ms`, `t_upstream_connect_ms`, `t_upstream_ttfb_ms`; reserved paths `/_ever/a.js`, `/_ever/a`; headers `X-Ever-Trace-Id`, `X-Ever-Error` |
| H07 | the `ever-otel` Service of the in-cluster agent; the collector route on clusters |
| H09 | reserved `OTEL_*` and `EVER_ONE_OTLP_*` variables (the user's value wins) |
| H10 | the deployment page shows new and regressed issues, vitals and the build record |
| H11 | `BuildPlan.reasons[]`; the plan block in the log; `builds.run` calls `BuildRecords` |
| H14 | ephemeral credential `purpose: browser`; `DataDriver` named per engine driver |
| H16 | `logs` and `observe` implement `DrainLegs`; `LogEntry.traceId`, `spanId`; `logs.stream`; the prom endpoint; scraping additions; new series; grammar terms of decision 21 |
| H17 | categories `telemetry` (`drain.failing`, `drain.paused`, `drain.recovered`, `traces.sampling_reduced`) and `errors` (`error.new`, `error.regressed`, `error.spike`, `vitals.regressed`); `cost.anomaly`, `cost.forecast_over_budget` in `billing` |
| H18, H23 | `tcp.open` for browser sessions; tokens of decision 53; `ActionApprovals` action `databrowser.write`; read slot `AuditTail` for the `audit` family |
| H24 | read slot `UsageReads`; quotas `drains.count`, `traces.spans`, `webanalytics.points`, `databrowser.sessions` |
| H25, H36 | the tabs of §5; the new actions in the matrix |
| H38, H48 | a cost hint opens a staged change (sleep, size) |
| H40, H41 | director stages `telemetry` and `inject`; ramp abort metric `new_issues`; read slot `SecurityTail` for the `security` family; the bot flag at collection |
| H42, H43 | preset field `telemetry.instrument`; `sourcemaps/` in the build output; Zero requirement **Z6** (start the SDK and stamp the route pattern when `EVER_ONE_OTLP_ENDPOINT` is set); invocation spans |
| H44 | slot `StoreBrowsers`; system dataset `web`; the collector writes through the gateway |
| H51, H52 | label `ever.tenant` on streams; sensitivity `data` needs a grant naming the database |
