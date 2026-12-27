# Spec 017: Inference gateway v0 — per-instance tokens, budgets and usage at cost

**Parents:**
- [`inference-gateway-spec.md`](../ever-one-platform/specs/inference-gateway-spec.md) (IG) — all of it; this spec says
  which parts v0 builds and which stay for the **inference gateway v1** (built on these tables, never replacing
  them);
- [spec 014](../014-ever-one-platform-api/spec.md) (the Inference control API v1 contract, the platform listener,
  `platform-fake`, the conformance suite) and [spec 016](../016-agent-runtime-v0/spec.md) §2.4 decision 18 (the
  relay this gateway serves);
- constitution I (a fake beside every provider), II, VI–VIII, XII.

---

## 1. What this adds

| Piece | Where |
|---|---|
| The **instance-facing data plane** (IG §3.1): `POST /v1/messages` (+ `/count_tokens`), `/v1/chat/completions`, `/v1/responses`, `GET /v1/models`, `GET /v1/budget` — mTLS with the instance certificate plus the `etlp_` bearer | `inference-gateway::proxy` |
| The **instance listener** in the `ever-one` binary: `ONE_INFERENCE_BIND` (+ `_TLS_CERT`, `_TLS_KEY`, `_CLIENT_CA` = the Instance CA, `_TRUST_DOMAIN`), `HttpSurface::instance_router()` | `crates/server/src/platform.rs`, `crates/http-api` |
| **Registration** (`PUT/DELETE /control/v1/instances/{id}`) with the policy intersection and `422 class_unusable` | `inference-gateway::{api, resolve}` |
| **Per-instance tokens**: minting, hashing at rest, daily rotation with 2 h overlap, revocation; written to the secrets backend through a `TokenSink` (`openbao` KV v2, `memory` for tests) | `inference-gateway::tokens` |
| **Budgets per working hour** (soft 80 % / hard 100 %, `on_exhausted`, overrides, the activity feed) and **spend caps** (instance, group, client, tenant daily + monthly, the Ever One global daily cap) | `inference-gateway::budget` |
| **Usage logging** (metadata only), the **hourly feed**, usage queries, the **usage statement** with at-cost totals **per model provider**, signed | `inference-gateway::{store, statement}` |
| **Kill switches** (instance, group, client, tenant, label, model provider; global is staff-only), checked per request and every 2 s during a stream | `inference-gateway::{api, proxy}` |
| Events `budget.soft`, `budget.hard`, `budget.override_applied`, `spend_cap.soft`, `spend_cap.reached`, `kill.applied`, `kill.lifted` on `GET /control/v1/events` | `inference-gateway::store` |
| A **fake model provider** (Anthropic + `OpenAI` wire, recorded responses, scripted 429 / 5xx / 529 / slow) | `crates/instance-fakes::provider` |
| The relay reads the streamed cost (§2.9) | `crates/instance-agent::relay` |

---

## 2. Decisions

### 2.1 Placement

1. **The data plane is the `inference-gateway` plugin's**, served on a third listener of the `ever-one` binary
   (IG §2: `tag:inference-gateway:443`, instances only). `HttpSurface` gains `instance_router()` beside
   `platform_router()`; the server mounts it on `ONE_INFERENCE_BIND` (unset = off, like `ONE_PLATFORM_BIND`) for
   plugins that declare `Capability::PlatformApi` (the instance API is part of the platform family; no new
   capability). Client certificates are verified against **the Instance CA** (`ONE_INFERENCE_CLIENT_CA`), and the
   instance is the certificate's URI SAN `spiffe://<trust domain>/instance/<id>` (`instance-proto::spiffe`). A
   connection without a certificate gets `401` on every route, as on the platform listener. Body limit 32 MiB
   (long agent contexts).
2. **The listener code is shared** with the platform listener: one `serve_on` with a peer mode (caller or
   instance), the same connection cap, handshake and header timeouts.

### 2.2 Model providers

3. **Pass-through upstreams, not the chat seam.** IG §2 names `crates/contracts/model-gateway` as the provider seam,
   but that contract is chat-shaped (messages in, one message out): it cannot carry the Anthropic Messages and
   `OpenAI` wire formats the runtimes need unmodified (streaming events, tools, thinking parameters, cache control).
   The gateway therefore forwards raw requests to a configured upstream per **model provider**:
   `model_providers.<id> = { wire: anthropic|openai, base_url, key_env, strip_prefix, regions[], trains_on_api_data }`.
   The chat seam stays the assistant's. Model ids are `provider/model`; the upstream gets `model` without the
   `provider/` prefix unless `strip_prefix = false` (OpenRouter).
4. **Keys** are read from the environment variable `key_env` names (v0). Custody in the secrets backend at
   `kv/ever-one/<env>/llm/<provider>` with quarterly rotation is the gateway v1's. Outbound hosts: the manifest lists the
   public provider hosts; configured `base_url`s are admitted through `ever-one-outbound` like every other
   operator-configured endpoint. The instance's bearer never leaves the gateway; the provider key never reaches an
   instance or a response.
5. **Prices** (`llm_prices`, IG §5) come from the plugin configuration (`prices[]`: model, per-million input /
   output / cache read / cache write, `price_source` `list|negotiated`, `valid_from`), loaded into the table at boot;
   the version of a price is `<model>@<valid_from>`. **An unpriced model is unroutable**: registration refuses a
   class whose models are all unpriced (`422 class_unusable`, reason `unpriced`), and a request never reaches an
   unpriced model, so no call is ever recorded at a cost of zero by omission. No prices are shipped in code:
   `deploy/inference-gateway/config.example.json` carries clearly marked example values; the real table is the
   operator's configuration.

### 2.3 Policy resolution (IG §4.1–§4.2)

6. **One pure function** intersects the layers per request: (1) the platform layer from configuration
   (`allowed_model_providers`, `allowed_models`, the price table), (2) the tenant layer (allowed providers and
   models, `max_list_price_usd_per_mtok` against the model's **output** price per million, `data_exclusions` as
   provider or model names), (3) the client layer (allowed providers, `allowed_regions` against the provider's
   `regions`, `no_training` against `trains_on_api_data`, `exclusions`), (4) the instance (the release's classes
   with primary and fallbacks, `runtime_providers_callable`). A lower layer only removes. The group layer carries
   only its cap. Layer 5's `allowed_models` override has no route in v1 of the contract: the gateway v1's.
7. **Registration** resolves once to refuse an unusable class (`422 class_unusable`, `reason` = the first cause:
   `excluded`, `unpriced`, `runtime`) and returns the tenant layer's version as `policy_version`. **Requests
   resolve again** against the current layers, so a narrowed tenant or client policy applies to the next call.
8. **A request's model** (`X-Ever-Task-Class`, default `code`; a missing or unknown class is `code`): allowed are
   the class's effective models plus the `cheap` class's (the relay's rule, spec 016 decision 18); a model given
   without its provider prefix matches by name. A model outside that set is **substituted** by the class's first
   effective model on the request's wire, with `X-Ever-Routed-From` (IG §4.2); with none on that wire, `403
   model_not_allowed`.
9. **Fallbacks:** on an upstream `429`, `5xx` (Anthropic's `529` included) or a connection error, and only before a
   byte went to the client, the gateway tries the class's next effective model **on the same wire** (the formats are
   not translated), at most 2 hops; every hop stays inside the effective policy, so it never crosses an exclusion.
   The answered request records `fallback_hop` and `routed_from`.

### 2.4 Tokens (IG §3.1)

10. **Minting is the gateway's:** `etlp_` + 32 random bytes (base64url), stored as SHA-256 only, valid **26 h**
    (24 h + the 2 h overlap); a registration mints one when the instance has no live token; a background task (every
    5 min, under an advisory lock) mints a new one once the newest is 24 h old, so the previous stays valid for the
    overlap. The token is written to the secrets backend at `kv-instances/<id>/llm` as `{token, expires_at}`, the
    item the runtime reads (spec 016 decision 16). Order: on registration the sink write precedes the row (so no
    transaction with an id waits on the network); on rotation the row commits first. A failed sink write is `503
    provider_unavailable` (retryable, not stored by idempotency).
11. **`TokenSink`** has two implementations in v0: **`openbao`** (KV v2 write to `<addr>/v1/<mount>/data/<id>/llm`
    and delete of `…/metadata/<id>/llm`, with a token from `token_env`, the write-only role of IG §3.1) and
    **`memory`** (tests and the local stack; refused unless the plugin's `allow_memory_sink` is set). The built-in
    `secrets-ever` edge of IG §8.1 is later self-hosting work.
12. **Each request** needs the instance certificate **and** a live token of the same instance (and
    `X-Ever-Instance`, when sent, must name it): otherwise `401`. Deregistration revokes every token and deletes
    the sink item. A kill switch **refuses** the scope's requests (`503 killed`) and keeps the tokens, so lifting
    restores service at once (IG §3.1 "revoked on any kill switch" read as refused; the effect is the same).

### 2.5 Budgets and caps (IG §4.3–§4.5)

13. **Bucket:** the caller's `hour_bucket` of the instance's latest `working` activity when it is less than an hour
    old (`POST /control/v1/activity`), else the UTC clock hour `YYYY-MM-DDTHH` (enforce on clock
    hours while the feed is late). Re-bucketing earlier charges when a late feed arrives is the gateway v1's.
14. **Per call:** before forwarding, the bucket's spend is checked; after the answer, its cost is charged in one
    transaction with the usage row, the hourly row and the cap counters. At `warn_ratio` the gateway emits
    `budget.soft`; at 100 % `budget.hard`, both once per bucket. A call already in flight may finish over the limit;
    the next is refused.
15. **`on_exhausted`:** `pause_task` (the default, and the one Ever Ops sets for automated instances) → every call
    past 100 % is `429 {"error":"budget_exhausted"}` with `Retry-After` (seconds to the next clock hour) and
    `X-Ever-Budget: exhausted`; the relay turns it into `budget.100` and the supervisor parks the task in
    `waiting_operator` (spec 016 decision 18, IA §7.3). `downgrade_class` → past 100 % only `cheap`-class models
    are served; `continue` → served; both stop hard at **200 %** of the bucket's limit.
16. **Overrides** (`POST …/budget-override`) set the named bucket's limit (audited, `budget.override_applied`); the
    approver role is recorded, never checked against a person (Ever Ops routes it, IG §4.5).
17. **Caps above the instance** use `llm_caps` counters charged in the same transaction: instance monthly, group
    monthly, client monthly, tenant daily and monthly (from the layers), and the Ever One global daily cap
    (`global_daily_cap_usd`, default **$500**). Soft at 80 % (`spend_cap.soft`), hard at 100 %:
    `429 {"error":"spend_cap_reached","scope":…}` for that scope's instances only. A caller's caps never touch
    another caller's instances; the global cap is the installation's.
18. **`managed`** changes nothing in enforcement; it is copied to usage rows and events.

### 2.6 Usage, cost per hour, statements (IG §4.4, §5)

19. **Every call** writes one `usage` row (metadata only: no prompt or response body, ever) and upserts its
    `usage_hourly` row (hour, instance, runtime, model, class) in the same transaction. Cost = tokens × the price in
    force, in USD rounded to 6 dp; the answer carries `X-Ever-Cost-Micros` (non-streamed) or the closing SSE comment
    of decision 24 (streamed).
20. **Cost per hour is reported** three ways: the hourly feed `GET /control/v1/usage/hourly` (every row carries
    `hour_utc`, `cost_usd` and the tenancy keys; cursor `<xid>-<seq>`, the provisioner's rule — a row that changes
    reappears after the cursor, and no row commits behind it), `GET /control/v1/usage?group_by=hour`, and
    `GET /v1/budget` for the instance itself.
21. **The usage statement** (`GET /control/v1/tenants/{t}/statements?period=YYYY-MM`) is computed from the hourly
    rows: lines per (client, group, instance, runtime, model, cost centre), `totals` by model provider (**the
    at-cost export per provider**), client, group, cost centre and runtime; `status` is `closed` from the 3rd day of
    the next month; signed with Ed25519 over the canonical JSON (sorted keys, `signature` empty) with the key from
    `ONE_INFERENCE_STATEMENT_KEY` (base64 of a 32-byte seed) or, without it, an ephemeral key logged as such
    (development); `key_id` names the key. No margin anywhere: usage is at cost. Persisted revisions, `adjustments[]` and
    `basis: reconciled` (the provider-invoice import) are the gateway v1's.
22. **Contract additions** are additive (spec 014 decision 16): `UsageHourlyRow`, `StatementLine` and `UsageRow`
    gain the fields IG §4.4 lists (provider, cache tokens, cost centre, labels, managed, price version and source,
    fallbacks); `UsageStatement` gains `totals` and `key_id`; `UsageQuery` gains `client_id`, `group_id`, `runtime`,
    `from`, `to` and `group_by`. The Inference control API document becomes **1.1.0**.

### 2.7 Kill switches (IG §8)

23. `POST /control/v1/kill` stores the switch caller-scoped; scopes `instance`, `group`, `client`, `tenant`, `label`
    (`key=value`), `model_provider` (the caller's instances only); `global` answers `403` (staff only, through
    configuration). Every request checks the active switches; a stream checks every 2 s and ends with a
    wire-shaped error event. Lifting is explicit (`DELETE`), audited, and emits `kill.lifted`.

### 2.8 Activity, capture, health, events

24. `POST /control/v1/activity` stores each instance's latest transition (state, `hour_bucket`, time) for decision
    13. **Capture** answers `501 not_implemented` naming the gateway v1: v0 stores no body. `GET /control/v1/health` lists
    the configured providers (`ok` = a key is present; no live probe). Events are pulled (`GET
    /control/v1/events?after=&wait=`, ≤ 30 s long poll); every event carries tenant, client, group, labels and
    `managed`, and `budget.hard` / `spend_cap.reached` carry `attention: "needs_look"` — **what Ever Ops turns into a
    needs-a-look item** (IG §3.2); push delivery is the provisioner's rule, also pull-only in v0.

### 2.9 The relay (spec 016)

25. A streamed answer's cost is known only at its end, after the headers. The gateway appends one SSE **comment**
    line `: x-ever-cost-micros=<n>` after the upstream's last event (SSE parsers ignore comments, so runtimes are
    unaffected); the relay reads it when the header is absent. The fake gateway of `instance-fakes` does the same,
    so the fakes keep the real wire.

### 2.10 Proof without live keys

26. **`instance-fakes::FakeProvider`** serves the Anthropic Messages and `OpenAI` Chat Completions / Responses wire
    on loopback from the spec 016 recordings (the model echoed), checks the provider key, and follows a script per
    call (`429`, `500`, `529`, a slow stream). The server e2e runs the real gateway on real Postgres behind both
    real mTLS listeners, with **the spec 016 relay** in front, and every rule has a known-bad control (§4).

### 2.11 Not in v0 (the gateway v1, each a named gap)

27. Shared concurrency counters across replicas (Valkey) and the per-provider limit; capture; the layer-5
    `allowed_models` override; re-bucketing on late activity; persisted statements with revisions and
    adjustments, the provider-invoice reconciliation (2 %); provider-key custody in OpenBao and rotation;
    `usage.anomaly`, `model_provider.degraded`; the `co_inf_*` metrics and GlitchTip (with the platform's metrics and
    alerting); monthly partitioning of `usage`; event push; the staff `/internal/*` routes. The tables are IG §5's,
    so the gateway v1 extends them.

### 2.11a In-flight limits, charging and hardening

28. **In-flight limits in v0**: per instance (`max_concurrent_per_instance`, default 4) and per tenant
    (`max_concurrent_requests`, default 200), counted in the process (`429 concurrency_limit`); they bound how far
    parallel calls can overshoot a budget or cap until the gateway v1's shared counters.
29. **Charging fails closed**: a call whose charge cannot be written is held in the process and the instance's next
    calls answer `503 accounting_unavailable` until it is written.
30. **A stream the client leaves is drained** (up to 5 min, kill switches still checked) for its final usage; a stream
    that still ends early (a kill) is charged at least its generated characters ÷ 4 and, without a reported input, the
    request's bytes ÷ 4. Every terminal Responses event (`completed`, `incomplete`, `failed`) carries usage.
31. **Hardening**: the body must be a JSON object whose `model` has 1–128 printable characters (`400`); a provider's
    `401` / `403` reaches the instance as `502 upstream_refused` (its body may echo a key fragment); `count_tokens`
    honours kill switches; `downgrade_class` without a cheap model on the route answers `budget_exhausted`; a cap
    refused on the check path emits `spend_cap.reached` once; an instance's tenant, client and group are fixed
    (`409 tenancy_fixed`); registrations of one instance id are serialised; a rotated token whose delivery failed is
    dropped so the next tick retries; the secrets backend gets a 10 s deadline; Ever One staff's global kill is the
    `global_kill` setting (`503 killed {scope: global}`).

### 2.12 Settled choices

1. Pass-through upstreams beside the chat seam (decision 3).
2. Unpriced models are unroutable; no prices in code (decision 5).
3. `max_list_price_usd_per_mtok` compares the output price (decision 6).
4. Kill refuses and keeps the token (decision 12).
5. `downgrade_class` / `continue` stop hard at 200 % (decision 15).
6. Global daily cap $500, tenant caps only when the caller sets them (a $200 default for new tenants is the
   caller's to send).
7. The SSE cost comment (decision 25).
8. Ephemeral statement key without `ONE_INFERENCE_STATEMENT_KEY` (decision 21).

---

## 3. Plugin and crate surface

- `inference-gateway`: new modules `proxy`, `resolve`, `budget`, `tokens`, `store`, `statement`; migration
  `20261025200000_gateway_v0.sql` (IG §5 tables in `p_inference_gateway`); config `model_providers`, `prices`,
  `platform`, `token_sink`, `allow_memory_sink`, `global_daily_cap_usd`, `statement_key_env`.
- `http-api`: `HttpSurface::instance_router()`. `platform-api`: `InstanceIdentity`, the additive fields of
  decision 22. `server`: the instance listener, its boot marker
  `ever-one platform: inference listener (mTLS, instance certificates) serving`.
- `instance-fakes`: `FakeProvider`; the fake gateway's cost comment. `instance-agent`: the relay's comment reader.
- `platform-fake` and the conformance suite: the new fields; the capture steps move from
  `lifecycle.inference_registration_and_kill` to a new `lifecycle.inference_capture` (the gateway v1), so the real service
  **passes** registration and kill switches.

## 4. Acceptance criteria

| # | Criterion | Proof |
|---|---|---|
| A7-1 | The intersection never widens; runtime and price filters; `class_unusable` reasons | unit, table-driven |
| A7-2 | Budget arithmetic: soft, hard, `downgrade_class` / `continue` at 200 %, overrides, bucket choice, cost math | unit |
| A7-3 | A call through **the relay** to the real gateway reaches the fake provider with the provider key and without the instance token; usage row, hourly row, cost header / comment, the relay's usage sample | e2e |
| A7-4 | **Budget stop → needs a look:** past 100 % the gateway answers `429 budget_exhausted`, emits `budget.soft` then `budget.hard` with `attention: needs_look` and `managed`; the relay raises `budget.100` (source `gateway`), which the supervisor turns into `waiting_operator` (spec 016 contract scenario 7); an override serves again | e2e |
| A7-5 | **Cost per hour is reported:** the hourly feed and `group_by=hour` give the hour's cost; the statement's lines sum to its totals, its per-provider totals equal the hourly rows, and its signature verifies | e2e |
| A7-6 | Known-bad controls: no certificate, a wrong token, a token of another instance, a revoked token → `401`; a model outside policy → substituted or `403`; an unpriced or excluded class → `422`; a killed scope → `503` (lifted → served); another caller's tenant or instance → `404`; global kill → `403`; a tenant cap stops that tenant only; a fallback never crosses an exclusion | e2e |
| A7-7 | No provider key or gateway token in any response, log line the test captures, or database column (hashes only) | e2e |
| A7-8 | The conformance suite: the real service passes `lifecycle.inference_registration_and_kill`; its skips are `machine_create_run_destroy`, `cost_report_and_statement`, `tenant_owned_target`, `inference_capture` | e2e |
| A7-9 | Token rotation keeps the previous token for 2 h; the `openbao` sink writes and deletes the right KV paths | unit + e2e |

## 6. Not in this spec

The gateway v1 (decision 27), the self-host `secrets-ever` edge, metrics, dashboards and alerts.

## 7. Constitution check

I (fakes beside every provider: `FakeProvider`, the token sink double), II (one plugin, no plugin-to-plugin
dependency), VI (this spec, approved before its build), VII–VIII (tests first per rule, a known-bad control
each), XII (no secret printed or stored in clear: hashes only, keys from the environment).
