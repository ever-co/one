# Plan H24: billing and quotas for hosting

Spec: [spec.md](spec.md). Constitution check: spec §8.

## 1. Data model (`p_billing`, owned by `billing`; existing tables unchanged except additive columns)

```sql
CREATE EXTENSION IF NOT EXISTS btree_gist;            -- trusted extension (PostgreSQL ≥ 13)

CREATE TABLE p_billing.rate_card (
  id TEXT PRIMARY KEY,                                 -- rate_<ulid>
  meter TEXT NOT NULL, class TEXT NOT NULL DEFAULT '', location TEXT NOT NULL DEFAULT '',
  micro_usd BIGINT NOT NULL CHECK (micro_usd >= 0), per BIGINT NOT NULL CHECK (per > 0),
  active_from TIMESTAMPTZ NOT NULL, source TEXT NOT NULL CHECK (source IN ('operator','staff','provider-sync')),
  cost_basis JSONB,                                    -- {provider, price_id, monthly_minor, currency, fx_date, divisor}
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (meter, class, location, active_from)
);

CREATE TABLE p_billing.spans (
  id TEXT PRIMARY KEY,                                 -- spn_<ulid>
  workspace_id TEXT NOT NULL, meter TEXT NOT NULL,
  subject TEXT NOT NULL,                               -- res_…/<process>, srv_…, vm_…, vol_…, bkt_…
  class TEXT NOT NULL DEFAULT '', location TEXT NOT NULL DEFAULT '',
  quantity BIGINT NOT NULL CHECK (quantity > 0),       -- replicas, GiB, …
  project_id TEXT, environment_id TEXT, resource_id TEXT, tenant_ref TEXT,
  span TSTZRANGE NOT NULL, open_key TEXT NOT NULL UNIQUE, rolled_until TIMESTAMPTZ,
  EXCLUDE USING gist (subject WITH =, meter WITH =, span WITH &&)
);
CREATE INDEX spans_open ON p_billing.spans (workspace_id) WHERE upper_inf(span);
CREATE INDEX spans_to_roll ON p_billing.spans (rolled_until);

ALTER TABLE p_billing.usage
  ADD COLUMN project_id TEXT, ADD COLUMN environment_id TEXT, ADD COLUMN resource_id TEXT,
  ADD COLUMN class TEXT, ADD COLUMN rate_id TEXT, ADD COLUMN tenant_ref TEXT;
CREATE INDEX usage_project ON p_billing.usage (workspace_id, project_id, at) WHERE project_id IS NOT NULL;

ALTER TABLE p_billing.accounts
  ADD COLUMN cap_mode TEXT NOT NULL DEFAULT 'pause' CHECK (cap_mode IN ('pause','hard')),
  ADD COLUMN hard_scope TEXT NOT NULL DEFAULT 'non-production' CHECK (hard_scope IN ('non-production','all')),
  ADD COLUMN alerted_90_period TIMESTAMPTZ,
  ADD COLUMN trusted BOOLEAN NOT NULL DEFAULT false;   -- staff flag; other tiers are derived

CREATE TABLE p_billing.quota_usage (workspace_id TEXT NOT NULL, key TEXT NOT NULL, used BIGINT NOT NULL DEFAULT 0,
  reconciled_at TIMESTAMPTZ, PRIMARY KEY (workspace_id, key));
CREATE TABLE p_billing.quota_reservations (idempotency_key TEXT PRIMARY KEY, workspace_id TEXT NOT NULL,
  key TEXT NOT NULL, delta BIGINT NOT NULL, released_at TIMESTAMPTZ, created_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_billing.quota_overrides (workspace_id TEXT NOT NULL, key TEXT NOT NULL, project_id TEXT NOT NULL
  DEFAULT '', limit_value BIGINT NOT NULL, set_by TEXT NOT NULL, reason TEXT NOT NULL,
  set_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (workspace_id, key, project_id));
CREATE TABLE p_billing.budgets (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL,
  monthly_minor BIGINT NOT NULL CHECK (monthly_minor > 0), thresholds INT[] NOT NULL DEFAULT '{50,80,100}',
  alerted JSONB NOT NULL DEFAULT '{}', UNIQUE (workspace_id, project_id));
CREATE TABLE p_billing.statements (workspace_id TEXT NOT NULL, period_start TIMESTAMPTZ NOT NULL,
  body JSONB NOT NULL, signature TEXT NOT NULL, key_id TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (workspace_id, period_start));
CREATE TABLE p_billing.hard_cap_actions (workspace_id TEXT NOT NULL, subject TEXT NOT NULL, previous JSONB NOT NULL,
  acted_at TIMESTAMPTZ NOT NULL, restored_at TIMESTAMPTZ, PRIMARY KEY (workspace_id, subject, acted_at));
```

## 2. Contract (`crates/contracts/billing`, additive)

- `Meter`: `WorkloadMinutes`, `ManagedNodeFeeMinutes`, `ObjectGibHours`, `EgressBytes`, plus H31's `VmVcpuMinutes`,
  `VolumeGibHours`, H32's `SnapshotGibHours` and `Ipv4Hours`, and H33's `CiRunnerVcpuMinutes` (whichever spec is built
  first adds them; `ALL` grows; wire names fixed in spec decision 3). Builds use the existing `RunnerSeconds` (spec
  decision 3a); there is no build meter.
- `GatedWork::ManagedCapacity` (builds keep `TaskStart`, as H11 uses it).
- `Spans` slot: `open(SpanOpen { open_key, workspace, meter, subject, class, location, quantity, attribution, at })`,
  `close(open_key, at)`, `change(open_key, new_open_key, quantity|class, at)` (close + open in one call); no-op without
  `billing`.
- `Quotas` slot: `declare(QuotaSpec)`, `reserve(workspace, key, delta, idempotency_key) -> Result<(), QuotaExceeded>`,
  `release(idempotency_key)`, `limit(workspace, key) -> Option<i64>`; `QuotaExceeded { key, limit, used, tier, raise }`;
  `QuotaCounter` trait (`async fn count(&self, workspace) -> Result<i64>`). Without `billing`: reservations succeed and
  `limit` returns the spec's plugin-config default.
- `Tier` enum (`New`, `Carded`, `Verified`, `Trusted`).

## 3. Jobs, programs, schedules

| Name | What |
|---|---|
| schedule `billing.spans.roll` (hourly, and before close/cancel/team deletion) | for spans with `rolled_until < hour end`: emit `UsageEvent` per span-hour (id `span:<id>:<hour>`, priced later by the rate active at that hour), advance `rolled_until` in the same transaction as the usage rows |
| schedule `billing.quotas.reconcile` (daily) | call each declared counter; fix `quota_usage`; event on drift |
| schedule `billing.alerts` (extended) | 75 %, 90 %, budgets, `quota.near/reached` events |
| program `billing.hard_cap` (per workspace, exclusivity `billing-cap`) | `wait_24h` (notices at 0/12/23 h) → `snapshot` (replica counts, node/VM states in scope) → `scale_and_stop` (through H03 actions as the system principal, audited) → `Wait` for resume → compensation `restore` |
| program `billing.lapse` (per canceled workspace) | notices day 0/3/6 → `stop_managed` day 7 → `offer_export` (spec 019) → `Wait` day 30 → `destroy_if_exported_or_due` |
| schedule `billing.statements` (at period close, inside `close_one`) | build lines with attribution, sign, store |
| job `billing.provider_price_sync` (daily, optional) | read prices through the provisioner/cloud `price()` seams (H27), propose `rate_card` rows (`source = provider-sync`), staff approve |

Pricing at period close: `period_lines()` joins `usage` (span-derived rows carry `rate_id` chosen by the roll-up at
the hour's start) with `rate_card`; other meters keep `Rates`. Stripe meter mapping (spec 013 decision 13) gains
`ever_workload_minutes`, `ever_managed_node_fee_minutes`, `ever_object_gib_hours`, `ever_egress_bytes` and
`ever_<wire name>` for the H31–H33 meters; unmapped meters are refused.

## 4. HTTP surface

`GET /v1/billing/usage?group_by=meter|project|environment|resource|day&from=&to=` (extended), `GET
/v1/billing/usage/export?format=csv|json`, `GET /v1/billing/forecast`, `GET /v1/billing/spans?open=true`, `GET
/v1/billing/quotas`, `PUT /v1/billing/quotas/{key}/override` (staff), `GET|POST /v1/billing/budgets`, `PATCH|DELETE
/v1/billing/budgets/{id}`, `PUT /v1/billing/cap`, `PUT /v1/billing/cap-mode`, `GET /v1/billing/catalogue` (public),
`POST /v1/billing/rates` (staff), `GET /v1/billing/statements[/{period}]`. Topic `billing:<workspace>` (`usage.updated`,
`quota.*`, `budget.threshold`) with allow-listed fields.

## 5. Frontend

`packages/plugins/billing`: the usage page (spec decision 22) replacing the current usage section in
`team-billing.tsx` additively (existing sections stay): cap bar, forecast card, meter table, attribution breakdown with
a stacked daily chart (kit `TimeChart`), open spans list, quotas table with "how to raise", budgets editor, cap mode
switch with a scope explanation, statements list, a link to the public catalogue page (`/pricing/catalogue`, public
route rendered from `GET /v1/billing/catalogue`).

## 6. Tests

Unit: span roll-up arithmetic (minute rounding per span-hour, quantity changes), rate selection across `active_from`,
cost-basis validator, tier derivation, forecast. Integration (real Postgres): exclusion constraint, roll-up idempotency
with a killed job, quota reservations under 50 concurrent tasks (control without lock), reconcile drift, pause matrix
through `BillingGates`/`DeployGates`, hard cap and lapse programs with the fake clock, statements signing. e2e: the
invoice scenario (scenario 1) with `payments-fake` and `compute-fake` producers; the existing spec 004/013 suites unchanged. Load:
usage queries on the seeded corpus.

## 7. Phases

1. Contract additions, rate card, spans + roll-up, attribution columns (A-H24-1…4).
2. Quotas slot, tiers, reservations, reconcile, initial declarations from `compute` (A-H24-5, 6).
3. Pause semantics for hosting, 90 % alert, budgets, hard cap (A-H24-7, 8).
4. Forecast, statements, public catalogue, lapse program (A-H24-10…12).
5. Usage page, CLI, MCP, docs (`docs/platform/billing.md` hosting section, `quotas.md`, the catalogue page)
   (A-H24-9, 13, 14).
