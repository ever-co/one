# Spec — Inference gateway (Ever One plugin `inference-gateway`)

> **Key decisions.** The gateway is a **Ever One plugin**: `crates/plugins/inference-gateway` in
> **`ever-co/one`** (Apache-2.0, Rust + SolidJS), loaded by Ever One's plugin host (`crates/plugin-host`,
> manifest and capabilities through `crates/plugin-api`; the host conventions are in the repo's
> `specs/001-platform`), deployed as `ever-one-inference-gateway`. It holds the model-provider keys,
> routes and meters every model call, enforces budgets and kill switches, and produces the inference
> cost that the provisioner's signed `CostStatement` passes through at cost
> ([`../README.md`](../README.md) §1, PS §9.3).
> - **General Ever One platform API.** The **Inference API** (§3.2) has tenant + quota semantics and
>   path versioning. Ever Ops is client #1; Ever Apps hosting and Ever Zero agents are the next callers.
>   Nothing in the contract is Ever Ops-specific: Ever Ops' provider / customer / engagement ids travel as
>   `tenant_id` / `client_id` / `group_id` plus opaque labels (§3.3).
> - **All runtimes from day one:** Claude Code / Agent SDK, Codex, OpenClaw, OpenHands, and the
>   reserved `ever-zero` runtime when Ever Zero agents are ready; each is evaluated against the gateway
>   (§9).
> - **Operated and automated agents:** instances registered with `managed = false` (automated agents)
>   get exactly the same budgets, caps and kill switches as human-operated ones; only the human who
>   answers a budget event differs (§4.5).
> - **Usage at cost to the provider:** the per-tenant **usage statement** (§4.4) feeds the
>   `inference_usd` column of the provisioner's signed `CostStatement` (PS §9.3), the only document Ever
>   Ops books for the at-cost line on the **provider's payout statement**; the usage statement itself is
>   evidence. No margin is added anywhere in the chain. Ever One has no buyer-facing prices: buyers buy
>   hours on Ever Now and never see tokens or inference cost.
> - **Self-hosting:** a self-hosted Ever One runs this plugin with the operator's own model-provider keys
>   and either OpenBao or Ever One's built-in secrets backend (§8.1); Ever Ops and Ever Now are
>   self-hostable too.
>
> **Ever One and Ever Ops.** **Ever Ops** (`ever-co/ops`) owns budget *policy* and everything billable:
> it registers each instance with its budget and routing policy, sets per-tenant and per-client policy
> layers, reads usage and cost back, and calls the kill switches — all through the Inference API, the
> contract of README §2. The agent runtime on the machine calls the gateway directly with a per-instance
> token the **gateway mints** (§3.1). Ever Ops handles policy, billing, operators and approvals; Ever One
> handles keys, routing, accounting and the service itself. Wire names (`X-Ever-*` headers, the `etlp_`
> token prefix, the `ever-local` relay key) are part of the wire contract; metric names use Ever One's
> `co_` prefix (§7).

*The component that stands between every agent instance and the model providers: it holds the provider
keys, enforces per-instance budgets and routing, logs usage for cost statements and reports, and
is the kill switch for runaway cost. Referenced by the [agent runtime](instance-agent-spec.md) (IA),
[provisioning](provisioning-spec.md) (PS) and Ever Ops' security and metering design. In this spec
**model provider** means Anthropic, OpenAI, Google, OpenRouter, local; **tenant** means an Ever One tenant
(for Ever Ops: an Ever Ops provider, i.e. an agency); **client** means a tenant's
customer (for Ever Ops: an Ever Ops customer); **caller** means the Ever One API client (Ever Ops, later
Ever Apps hosting, Ever Zero).*

## 1. Goals and non-goals

- Instances never hold model-provider keys; they hold a per-instance gateway token (short-lived, rotated).
- Enforce `agent.toml [models]`: task-class routing, fallbacks, per-working-hour USD budget, allowed
  model providers per client (data-residency / provider exclusions) and per tenant (§4.1).
- Record every request's token usage and cost by instance, task, model, task class, and by the tenancy
  keys (tenant, client, group, opaque labels such as Ever Ops' team engagement), for the per-tenant usage
  statement (§4.4, evidence) behind the `inference_usd` column of the provisioner's cost report and
  signed `CostStatement` (PS §9.3) — which carry the at-cost line on the provider's payout statement and
  Ever Ops' cost-per-billable-hour (margin) view — and for tier tuning; never expose tokens or
  inference cost to end customers.
- Provide one OpenAI-compatible and one Anthropic-compatible endpoint so **every runtime from day one**
  (Claude Code / Agent SDK, Codex CLI, OpenClaw, OpenHands; later Ever Zero agents) works
  unmodified by pointing its base URL / API key env at the gateway (in practice at the runtime's local
  relay, IA §4.4, which forwards here).
- Serve **many callers and many tenants**: a tenant's policy and spend can never affect another
  tenant's instances, a caller only sees the tenants it registered, and usage queries are always scoped.
- Treat operated and automated instances identically for policy, budgets, caps and kill switches.
- Run hosted (Ever's keys) and self-hosted (the operator's keys) from the same code (§8.1).
- Non-goals: prompt caching logic (left to model providers), content moderation of customer code,
  long-term storage of prompt bodies (not stored by default; see §6), any price, payment or invoice a
  buyer sees (prices and payments are Ever Now's; Ever One never talks to buyers about money), deciding
  budgets (the caller sets them; the gateway enforces them), adding a margin to model cost (billed
  to the provider at cost).

## 2. Placement and reuse

- Rust plugin (axum routes mounted by the plugin host) in `ever-co/one`
  (`crates/plugins/inference-gateway`), deployed as its own Ever One process
  (`ever-one-inference-gateway`) in the Ever One namespace; reachable from instances only over the
  tailnet (`tag:inference-gateway:443`, PS §6.2), and from callers only on the control port
  (`tag:inference-gateway:9443`, from `tag:ever-ops` and future caller tags); horizontally scalable; state
  in Ever One's Postgres database `ever_one_inference` (budgets, usage, policies, statements) and Valkey
  (per-minute counters). Callers never read these tables; they use §3.2.
- Reuse: Ever One's own model seam — `crates/contracts/model-gateway` with the existing
  `crates/plugins/model-openrouter` and `crates/plugins/model-fake` (for tests) — as the model-provider
  seam; add model providers
  `anthropic`, `openai`, `openrouter`, `google`, `local` (Ollama/vLLM for internal tests, later Ever
  One-hosted inference or Ever Nodes). The budget/accounting layer is new; the monthly settlement with
  each caller is recorded on Ever One's existing ledger (`crates/ledger`) per tenant (§4.4).

## 3. Interfaces

### 3.1 Instance-facing (the runtime's API)

| Endpoint | Compat | Notes |
|---|---|---|
| `POST /v1/messages` | Anthropic Messages API (incl. streaming, tools, thinking params pass-through) | Claude Code / Agent SDK set `ANTHROPIC_BASE_URL` + `ANTHROPIC_API_KEY` (on the machine these point at the local relay with the constant `ever-local`; the relay adds the real gateway token, IA §4.4); OpenClaw and OpenHands use the same route for Anthropic models |
| `POST /v1/chat/completions`, `/v1/responses` | OpenAI-compatible | Codex CLI, OpenHands, OpenClaw via `OPENAI_BASE_URL`; the reserved `ever-zero` runtime uses whichever surface its adapter declares (IA §6.10) |
| `GET /v1/models` | both | returns only the models the instance may use (from its resolved policy, §4.1) |
| `GET /v1/budget` | ours | remaining USD this working hour, soft/hard thresholds, current task class |
| request headers | `X-Ever-Task-Id`, `X-Ever-Task-Class` (plan/code/review/cheap/chat), `X-Ever-Run`, `X-Ever-Runtime` (`claude-code` \| `codex` \| `openclaw` \| `openhands` \| `ever-zero`), `X-Ever-Instance` (derived from token; a mismatch is refused) | the runtime's relay sets them per request (IA §4.4); `X-Ever-Runtime` feeds the per-runtime usage split (§7, §9) |
| response headers | `X-Ever-Cost-Micros` (request cost in USD micros), `X-Ever-Routed-From` (when the model was substituted), `X-Ever-Budget` (`ok` \| `soft` \| `exhausted`) | read by the relay for local counters and diary samples (IA §4.4) |

Authentication: bearer **gateway token** `etlp_…` = opaque, hashed at rest, bound to `instance_id`,
TTL 24 h. **Minting and rotation are the gateway's**: when the caller registers an
instance (§3.2) the gateway mints a token and writes it to the secrets backend at
`kv-instances/<instance_id>/llm` through its own narrowly scoped role (OpenBao: write-only on
`kv-instances/data/*/llm`; built-in backend: the same address, §8.1); it writes a new version daily and
keeps the previous one valid for 2 h of overlap. The runtime reads it through the secrets edge
(`bao-edge`) and re-reads every hour and on any 401 (IA §3.4, §4.2). The token never passes through the
caller, and the Runtime API's `POST /v1/instance/secrets/lease` never carries it: that route leases
only the caller's own items (`{item: "mcp/<server>"}`, IA §4.2). Revoked on deregistration, on the
caller's pause/suspend/destroy (the caller calls the matching kill or deregister, §3.2) and on any kill
switch. Every request must also present the instance's mTLS certificate (Ever One's Instance CA, PS
§5.4; URI SAN `spiffe://one.ever.co/instance/<id>`, 7-day TTL, renewed at ⅔)
whose URI SAN matches the token's instance.

### 3.2 Inference API (caller → Ever One control API)

The contract of README §2 ("Inference API"), a **general Ever One platform API**. **This
section is the authoritative definition** (the ownership table is PS §2A): Ever Ops' API
documentation only points here and names the Ever Ops jobs that call each route. Port 9443 on
the tailnet, mTLS with the caller's identity (`spiffe://one.ever.co/caller/<caller>/<env>`, e.g.
`caller/ever-ops/prod`; issued by Ever One's caller CA, PS §2A.1), path-versioned `/control/v1`
(additive changes only within a version; a breaking change ships as `/control/v2` and both are served
for ≥ 90 days), OpenAPI document published with each release, `Idempotency-Key` on every mutating call
(same rules as PS §2A.2), `application/problem+json` errors. **Tenancy:** every route is scoped to the
caller; a caller may only name tenants it registered (`PUT /control/v1/tenants/{tenant_id}/policy` creates
the tenant row for that caller); anything else is `404`. **Quotas:** per-tenant spend caps and
concurrency (§4.4) are part of the tenant policy and enforced here, independently of the caller.

| Method and path | Purpose | Body → response |
|---|---|---|
| `PUT /control/v1/tenants/{tenant_id}/policy` | **tenant layer** (§4.1): allowed model providers and models, max list price per million tokens, data-handling exclusions, daily and monthly spend caps and max concurrent requests for all of that tenant's instances | `TenantPolicy` → `200` (versioned; audited with the caller's human subject — for Ever Ops, the Ever Ops staff member) |
| `PUT /control/v1/tenants/{tenant_id}/clients/{client_id}/policy` | **client layer**: allowed model providers, allowed processing regions (e.g. `eu-strict`), "no training" (all commercial APIs), named exclusions, client monthly cap | `ClientPolicy` → `200` |
| `PUT /control/v1/tenants/{tenant_id}/groups/{group_id}/policy` | optional **group layer** (for Ever Ops: an engagement; a team purchase is one engagement, so this is also the team's shared monthly cap) | `GroupPolicy` → `200` |
| `PUT /control/v1/instances/{instance_id}` | **register / update an instance** before its machine is created (PS §7.3 P3): `{tenant_id, client_id, group_id?, labels{…} (opaque, ≤ 16 keys), managed: bool, runtime, models: <the pinned release's [models] (classes, fallbacks)>, budget: {usd_per_working_hour, warn_ratio, on_exhausted}, monthly_cap_usd?, cost_centre: production \| trial \| eval \| e2e, runtime_providers_callable[]}` | `InstanceRegistration` → `200 {token_kv_path, policy_version}`; the token itself is never returned |
| `DELETE /control/v1/instances/{instance_id}` | deregister: revoke all tokens, keep usage rows | → `204` |
| `POST /control/v1/activity` | the instance's `working`/`waiting`/`paused` transitions and hour buckets, so waiting time accrues no budget (the caller forwards them from its meter fold; Ever Ops does) | `{events: [{instance_id, state, at, hour_bucket}]}` → `202` |
| `POST /control/v1/instances/{instance_id}/budget-override` | raise the cap for the current working hour (or set `budget_override` on `resume_task`); for an **operated** instance the approver is its operator, for an **automated** one the human the caller routes the event to (§4.5) | `{hour_bucket, limit_usd, approver_subject, approver_role: operator \| buyer \| provider_admin, reason}` → `200` (audited `llm.budget.override`) |
| `GET /control/v1/usage?tenant_id=&client_id=&group_id=&instance_id=&label=<key>:<value>&runtime=&from=&to=&group_by=model\|class\|runtime\|hour\|instance\|group\|client\|label:<key>` | usage and cost read-back; `tenant_id` is **mandatory** for any query not keyed by `instance_id`, so one tenant's view never includes another's rows | → rows `{…, input, output, cache_read, cache_write, cost_usd, requests, fallbacks}` |
| `GET /control/v1/usage/hourly?tenant_id=&after=<cursor>` | append-only hourly feed of `llm_usage_hourly` for the caller's tenants; Ever One's cost report (PS §9.3) reads it internally, a caller may read it for live budget and spend views — **never to book** (§4.4) | → `{rows[], cursor}` |
| `GET /control/v1/tenants/{tenant_id}/statements?period=YYYY-MM` | the **usage statement** (§4.4): the at-cost inference lines for a month, per client / group / instance / model, with revision and basis — **evidence** behind the `CostStatement`'s `inference_usd` (PS §9.3), not a booking document | → `UsageStatement` (JSON; CSV link) |
| `POST /control/v1/kill` / `DELETE /control/v1/kill/{kill_id}` | kill switches **callable by the caller** (§8): scope `instance` \| `group` \| `client` \| `tenant` \| `label {key, value}` (Ever Ops' agent-release kill = `label release=<slug>@<ver>`) \| `model_provider` \| `global` (global is Ever One staff only) | `{scope, id, reason, issued_by}` → `{kill_id}`; effect within 5 s; lift is explicit and audited |
| `POST /control/v1/instances/{instance_id}/capture` | operator debug capture of bodies for ≤ 24 h (§6) | `{hours ≤ 24, approver_subject, reason}` → `{capture_id}` |
| `GET /control/v1/health` | readiness for the caller's dependency checks | → status per model provider |

**Events to the caller** (pushed to the caller's registered event endpoint — Ever Ops' `POST
/internal/platform-events` — same envelope and delivery rules as PS §2A.4, also readable via `GET
/control/v1/events?after=`; every event carries `tenant_id`, `client_id`, `group_id`, the instance's
labels and `managed`): `budget.soft` (80 %), `budget.hard` (100 %), `budget.override_applied`,
`spend_cap.soft` / `spend_cap.reached` (tenant, client or group caps), `kill.applied` / `kill.lifted`,
`usage.anomaly` (> 2× hourly budget in a day), `model_provider.degraded`. Ever Ops turns them into
needs-a-look items and operator notifications (operated instances) or provider/buyer notifications
(automated instances, §4.5); no event carries a price meant for a buyer. The runtime learns of
`budget.hard` itself from the `429` (IA §4.4).

**Ever One staff endpoints** (internal, not part of the contract):
`GET /internal/usage?instance&from&to` (per model/class), `POST /internal/budgets/{instance}` (override),
`POST /internal/kill` (instance | client | label | tenant | global), `GET /internal/health`. They write
the same audit events as §3.2.

### 3.3 Tenancy mapping (Ever Ops as client #1)

The contract carries only Ever One concepts. How Ever Ops fills them (the other callers will publish
their own mapping):

| Contract field | Ever One meaning | Ever Ops fills it with |
|---|---|---|
| `caller` | the API client (from its certificate) | `ever-ops` |
| `tenant_id` | the isolation, quota and statement unit | the Ever Ops provider id (`prv_…` without prefix); caller-scoped, not linked to an Ever One workspace (proxy-8) |
| `client_id` | a tenant's customer; residency and data-handling layer | the Ever Ops customer org id |
| `group_id` | an optional shared-cap layer | the engagement id (a team purchase is one engagement) |
| `labels` | opaque key/values for grouping, filtering and `label` kills; never interpreted | `team_engagement`, `agent`, `tier`, `release` |
| `managed` | whether a human operator is assigned (informational: same policy either way) | the agent's `managed` flag (`true` = operated, `false` = automated) |
| `cost_centre` | production / trial / eval / e2e | from the instance mode |

## 4. Routing, policy layers and budgets

### 4.1 Policy layers

The effective policy of a request is the **intersection** of five layers; each layer can only narrow
what the layer above allows, never widen it:

| # | Layer | Set by | Contents |
|---|---|---|---|
| 1 | **Ever One** (platform) | Ever One staff (config in Git), or the operator of a self-hosted Ever One | global model allowlist, model-provider rate limits, emergency overrides, the `llm_prices` table |
| 2 | **Tenant** (Ever Ops: provider) | the caller (Ever Ops staff, per provider agreement) | allowed model providers and models, price caps, data-handling exclusions, tenant daily/monthly spend caps, max concurrent requests |
| 3 | **Client** (+ optional **group**) (Ever Ops: customer, engagement) | the caller (Ever Ops customer settings, residency, legal pack) | allowed model providers, allowed processing regions, "no training" (all commercial APIs), exclusions; client and group monthly caps |
| 4 | **Instance** | the caller at registration, from the pinned release manifest `[models]` | plan/code/review/cheap/chat classes, fallback lists, `[models.budget]` USD per working hour, `on_exhausted`; the instance's runtime limits which model providers it can call (IA §6.9) |
| 5 | **Instance overrides** | the caller (operator actions for operated instances, the routed approver for automated ones; audited) | `allowed_models` override, budget override for an hour |

If the intersection leaves a class with no usable model **for the instance's runtime**, registration
fails with `422 class_unusable` (the caller shows it before provisioning; validation of the agent
repository prevents most cases at authoring time, per runtime).

### 4.2 Resolution

Request model (as sent by the runtime) + task class header → policy model; if the runtime insists on a
model outside the effective policy, the gateway substitutes the policy model and sets
`X-Ever-Routed-From`. Fallbacks apply on model-provider 429/5xx/refusal (provider-specific), max 2 hops,
same task class, and only within the effective policy (a fallback may never cross a tenant or client
exclusion, and never to a model provider the runtime cannot call).

### 4.3 Budget accounting

Unit = **USD per working hour**, per `agent.toml [models.budget]`: every request's cost is
computed from its token counts × the versioned price table (`llm_prices`), summed per instance per
**working hour** (the hour buckets the caller's meter defines, not a rolling clock hour — the gateway
receives `working`/`waiting` transitions through `POST /control/v1/activity`, so waiting time does not
accrue budget); thresholds 80 % → `budget.soft` event (needs-a-look, low priority), 100 % → requests
return HTTP 429 with `Retry-After` and `X-Ever-Budget: exhausted`; the instance agent moves the task to
`waiting_operator` and raises `budget.hard`; the approver may raise the cap for that hour (Ever Ops calls
`budget-override`, audited) or the task continues in the next working hour. Tokens remain the internal
counters for routing and reports. Until the caller's activity feed for an hour arrives, the
gateway buckets by clock hour and re-buckets on arrival (the hard limit never waits for the feed).

### 4.4 Spend caps, cost and the usage statement (at-cost pass-through)

- **Cost model:** price table per model (versioned, loaded from config) → `cost_usd` per request. The
  table holds **what Ever One pays** the model provider (list price unless a negotiated rate is
  configured for that model provider, with `price_source`); Ever One's cost report joins the hourly feed
  with machine cost (PS §9.3), and Ever Ops' reports read that cost report, not this feed.
- **Caps above the instance:** group (team / engagement) monthly cap, client monthly cap, tenant daily
  and monthly caps (proxy-3, §10), and the Ever One global daily cap (proxy-1). Each cap has an
  80 % soft event and a 100 % hard stop that returns `429 {"error":"spend_cap_reached","scope":…}` to
  the affected instances only. A tenant's cap never stops another tenant's instances.
- **Concurrency guard:** per-instance max concurrent requests (default 4), per-tenant max concurrent
  requests (default 200, proxy-3) and per-model-provider global limits.
- **Settlement chain.** Ever One pays the model providers;
  each month it issues one **usage statement per tenant** from `llm_usage_hourly`. The usage statement
  is **evidence**: its per-instance totals become the `inference_usd` column of the provisioner's signed
  **`CostStatement`** (PS §9.3), and **only the `CostStatement` is booked** by the caller — the caller
  never books this statement or the hourly feed as a second source. For Ever Ops that means: Ever Now
  charges the buyer and pays Ever Ops (seller of record), and Ever Ops **deducts the provider's Ever One
  usage at cost on the provider's payout statement** with the kinds `machine`, `storage`, `egress` and
  `inference` (PS §9.3 mapping table; there is no `ai_credits` kind) — never with a margin, and the
  same for every provider; where a period's payouts do not cover it, the provider settles the
  balance with Ever Ops under Ever Ops' metering rules. Ever One records the settlement on its
  ledger (`crates/ledger`). Buyers never see inference cost: the provider sets its hourly prices in Ever
  Now, buyers buy hours, and tokens stay internal (IA §9.5).
- **`UsageStatement`** (`GET /control/v1/tenants/{tenant_id}/statements?period=`), one document per
  (caller, tenant, month):

  | Field | Meaning |
  |---|---|
  | `statement_id`, `caller`, `tenant_id`, `period` (`YYYY-MM`, UTC) | identity |
  | `revision`, `status` (`open` \| `closed`), `closed_at` | an open statement is re-computed hourly; it closes on the 3rd day of the next month; later corrections are `adjustment` lines in the next period, never edits |
  | `currency` (`USD`) | inference is priced in USD; the machine side (PS §9.3) converts |
  | `lines[]` | one per (client_id, group_id, instance_id, runtime, model, cost_centre): `{client_id, group_id, instance_id, labels, managed, runtime, model_provider, model, cost_centre, requests, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_usd (6 dp), price_version, price_source: list \| negotiated}` |
  | `adjustments[]` | `{reason (price_correction \| provider_credit \| reconciliation), ref_statement_id, client_id?, instance_id?, amount_usd}` — e.g. the model provider's monthly invoice differs from the computed cost by more than 1 % |
  | `totals` | `{cost_usd, by_client{}, by_group{}, by_cost_centre{}, by_runtime{}}` |
  | `basis` | `computed` (token counts × `llm_prices`) or `reconciled` (after the model-provider invoice import) |
  | `signature` | Ed25519 over the canonical JSON, Ever One's statement key (the caller stores it as evidence) |

  The cost report and `CostStatement` of PS §9.3 embed the same `cost_usd` per instance as
  `inference_usd`, so machine and inference pass-through lines come from one booked document.

### 4.5 Operated and automated instances

`managed` is recorded at registration and copied to usage rows, events and metrics. It changes **no
policy**: budgets, caps, the five layers, fallbacks and kill switches are identical, and the
engagement's gate mode (IA §7.4) does not relax any of them. It only tells the caller whom to involve:
for an operated instance, its operator; for an automated instance (no operator), Ever Ops routes
`budget.hard`, `spend_cap.*` and `usage.anomaly` to the person the provider designated (default: the
provider's admin, who bears the at-cost usage, approves a budget override and handles anomalies; the
buyer may ask for an override from Ever Ops' customer app — proxy-10). `on_exhausted = pause_task`
is the default for automated instances (no `downgrade_class` without a human who can see the effect),
set by the caller at registration.

## 5. Data model (gateway-owned tables, Ever One database)

`llm_tenants(caller, tenant_id, created_at, PRIMARY KEY (caller, tenant_id))`;
`llm_instances(instance_id PK, caller, tenant_id, client_id, group_id, labels jsonb, managed bool,
runtime, cost_centre, policy_version, registered_at, deregistered_at)`; `llm_usage(id, instance_id,
caller, tenant_id, client_id, group_id, labels jsonb, managed, runtime, task_id, task_class, provider,
model, requested_model, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_usd,
price_version, latency_ms, status, routed_from, fallback_hop, created_at)` partitioned by month (the
tenancy columns are copied from `llm_instances` at write time so usage stays attributable after
deregistration); `llm_usage_hourly(hour_utc, instance_id, caller, tenant_id, client_id, group_id,
labels jsonb, managed, runtime, model, task_class, cost_centre, requests, input_tokens, output_tokens,
cache_read_tokens, cache_write_tokens, cost_usd)`; `llm_statements(statement_id, caller, tenant_id,
period, revision, status, basis, document jsonb, signature, closed_at)`; `llm_budgets(instance_id,
hour_bucket, cost_usd, limit_usd, tokens_used, soft_sent_at, hard_sent_at)`; `llm_caps(scope, scope_id,
period, limit_usd, used_usd, soft_sent_at, hard_sent_at)`; `llm_policies(scope
platform|tenant|client|group|instance, scope_id, policy_json, version, updated_by, updated_at)`;
`llm_tokens(id, instance_id, token_hash, expires_at, revoked_at)`; `llm_kills(id, scope, scope_id,
reason, issued_by, created_at, lifted_at)`; `llm_prices(model, input_per_m, output_per_m,
cache_read_per_m, cache_write_per_m, price_source, valid_from)`. Ever Ops keeps its own copies only of
what it reads back through §3.2 (its `tenant_provider_id` columns hold `tenant_id`).

## 6. Logging, privacy, retention

- Default: **metadata only** (no prompt/response bodies). Bodies can be captured for one instance for up
  to 24 h by an operator action through the caller (`POST /control/v1/instances/{id}/capture`,
  debugging), stored encrypted, auto-deleted, audited (`llm.capture.*`); only the tenant's authorized
  subjects (for Ever Ops: operators of that instance's provider; for an automated instance, the
  provider's admin) can read the capture, through the caller.
- Redaction of secret patterns in the metadata path (model names/headers only, so trivial).
- Usage rows retained 24 months (margin analytics); statements per statute, default 7 years (like meter
  events and the ledger, IA Q-NEW-I2); budgets 90 days; tokens until revoked + 7 days.

## 7. Observability and alerts

Errors: the gateway reports its own errors to a self-hosted **GlitchTip**, project
`ever-one-inference-gateway` (Rust `sentry` crate pointed at GlitchTip's DSN; the DSN is optional for
self-hosters, §8.1). Prompt and response bodies never go into an error event.

Metrics (Ever One prefix `co_`; **Ever Ops keeps the metric registry**). These are all
the series the gateway emits: `co_inf_requests_total` (model_provider, model, class, runtime, status),
`co_inf_tokens_total` (kind = input/output/cache_read/cache_write, model), `co_inf_cost_usd_total`
(model, tier, runtime), `co_inf_latency_seconds` (histogram; p50/p95 in dashboards),
`co_inf_budget_events_total` (level), `co_inf_fallbacks_total` (model_provider), `co_inf_kill_switch`
(scope), `co_inf_cap_used_ratio` (scope), `co_inf_activity_feed_lag_seconds`,
`co_inf_token_revocation_failures_total`, `co_inf_statement_open` (period; 1 while a closed-by-the-3rd
statement is still open). Every series carries `caller`, `provider_h` (the hashed tenant id,
never the raw id) and `managed`; instance, client and group ids are never labels. Alerts: model-provider error rate > 5 % for 5 min; any instance > 2× its hourly budget in
a day (anomaly); global spend > daily cap; a tenant > 80 % of its daily cap; token revocation failures;
caller activity feed lag > 10 min (budgets fall back to clock hours); a statement that fails to close by
the 3rd of the month.

## 8. Security

Mesh-only exposure; mTLS (instance cert on 443, caller cert on 9443) plus Tailscale identity plus bearer
token on the instance port; tokens bound to the instance's tailnet IP/node; rate limits per token and per
tenant; model-provider keys from the secrets backend at `kv/ever-one/<env>/llm/<model provider>`, rotated quarterly; **kill switches**
per instance / group / client / label (agent release) / tenant / model provider (the caller may call all
of these, §3.2) and global (Ever One staff); a killed scope returns 503 with the reason; audit every
policy change, override and kill with the caller and the human subject the caller passes. On **hosted**
Ever One, tenants do not bring their own model keys (proxy-5).

### 8.1 Self-hosted Ever One

- **Same plugin, operator's keys.** A self-hosted Ever One (compose or Kubernetes, Ever One's own
  deployment docs) loads the same `inference-gateway` plugin; the platform layer (§4.1 layer 1) and the
  model-provider keys are the **operator's own**, stored in the operator's secrets backend. Nothing calls
  home: no Ever-hosted key, no Ever price table (the operator's `llm_prices` config, defaulting to the
  shipped list prices).
- **Secrets backend options.** (a) **OpenBao** through Ever One's `secrets-openbao` plugin (what hosted
  Ever One uses; the per-instance `llm` item and the `bao-edge` path allowlist as in §3.1); (b) for small
  self-hosts, Ever One's built-in **`secrets-ever`** backend (values envelope-encrypted in Ever One's own
  Postgres under the key ring from `ONE_SEAL_KEYS`, a file or env value — no extra service). With (b),
  the secrets edge the runtime talks to is served by Ever One itself with the same five paths (PS §2D),
  so the runtime is unchanged.
- **Statements still exist.** A self-hosted operator gets the same §4.4 statements per tenant; when a
  self-hosted Ever Ops points at it, the pass-through works the same way, with the operator as the party
  that pays the model providers.
- **Mixed mode.** A self-hosted Ever Ops may instead point at Ever's hosted Ever One (README §1); then the
  hosted rules (Ever's keys, proxy-5) apply to its tenants.

## 9. Tests and acceptance

- Unit: routing resolution table-driven tests, including the five-layer intersection (a lower layer can
  never widen) and runtime-specific model filtering; budget arithmetic incl. working-hour edges and late
  activity feeds; price math; cap arithmetic per scope; statement totals = sum of lines; adjustment lines
  never mutate a closed statement.
- Integration: fake model providers (`model-fake`: 429, 5xx, refusal, slow stream) → fallbacks and
  events; token minting into a fake secrets backend (OpenBao and `secrets-ever`) and daily rotation with
  overlap; kill switch mid-stream for each scope (including `label`); a fake caller exercising every §3.2
  route (idempotency, mandatory `tenant_id` on usage queries, a caller naming another caller's tenant →
  `404`, `422 class_unusable`).
- Tenancy: two tenants with different policies and caps: tenant A's cap stops only A's instances; a usage
  query scoped to A never returns B's rows; a fallback never crosses A's exclusions; two callers cannot
  see each other's tenants.
- **Per runtime:** for each of `claude-code` (cli and sdk), `codex`, `openclaw` and `openhands`, a
  run on a throwaway machine pointed at the gateway (through the relay) completes the agent's eval suite
  task; usage rows carry the right `runtime`; usage matches the model provider's dashboard within 2 %;
  budget exhaustion pauses the task and raises the budget event; `ever-zero` gets the same suite when its
  adapter exists.
- Operated vs automated: the same budget scenario on a `managed = false` instance produces identical
  enforcement and an event flagged `managed = false`.
- Self-host: the plugin boots in Ever One's compose profile with `secrets-ever`, operator keys and no
  network path to Ever's hosted services; a run completes; a statement is produced.
- Acceptance: no model-provider key present on any machine (grep + secrets-backend audit); no gateway
  token ever present in the caller's logs or database; its report gives cost per billable hour
  per tier for a test week; **the per-tenant monthly statement equals the sum of its instances' hourly
  rows** and the cost report's inference column for the same month.

## 10. Settled choices

| # | Topic | Choice |
|---|---|---|
| proxy-1 | Global daily spend cap | $500 a day by default, in the Ever One global layer (`global_daily_cap_usd`); spend beyond it needs a manual approval. |
| proxy-2 | Google and OpenRouter model providers on customer work | Allowed by default, excluding any model provider whose terms permit training on API data (none of the commercial tiers do); the terms are rechecked every quarter. |
| proxy-3 | Default policy for a new tenant (an Ever Ops provider) | The platform's model allowlist (layer 1), a daily spend cap of $200 and 200 concurrent requests, until the caller's staff raise them. |
| proxy-4 | Who carries model cost | Ever One pays the model providers and settles monthly per tenant from the usage statement (§4.4); Ever Ops bills it to the provider **at cost** as a deduction on the provider's payout statement, with no margin for any provider; buyers see hours bought on Ever Now, never tokens or inference cost. |
| proxy-5 | Tenants' own model-provider keys | On a **self-hosted** Ever One the keys are always the operator's (§8.1). On **hosted** Ever One tenants do not bring their own keys: one key set, one audit trail. |
| proxy-6 | Budget hard stop while the caller's activity feed is late | Enforced on clock hours and re-bucketed when the feed arrives: it may stop a little early, never late. |
| proxy-7 | Ever One-hosted inference (`local` model provider on Ever One GPUs or Ever Nodes) for customer work | Internal tests and eval only, until a model, a residency statement and the Nodes audit (PS Q-NEW-P17) exist. |
| proxy-8 | Linking an Ever Ops provider's `tenant_id` to an Ever One **workspace** (`crates/tenancy`) | Tenants are caller-scoped and not linked to a workspace: Ever Ops settles for all its tenants through the booked `CostStatement` (PS §9.3). |
| proxy-9 | Statement currency | USD for inference (model providers bill in USD); the machine side converts EUR to USD at the ECB daily rate of the cost hour (PS §9.3), so a pass-through line never mixes currencies. |
| proxy-10 | Who approves a budget override for an **automated** instance | The provider's admin, because the extra inference is the provider's at-cost usage; the buyer can ask for an override from Ever Ops' customer app, which notifies the provider's admin; until someone approves, `pause_task` holds. The gate modes of IA §7.4 cover the agent's actions, not the provider's spend. |
