# Plan H53: marketplace

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model

```sql
-- p_marketplace (money: BIGINT micro-USD for rates, minor units for amounts; never floats)
CREATE TABLE p_marketplace.partners (             -- ptn_…
  id TEXT PRIMARY KEY, name TEXT NOT NULL, legal_name TEXT, security_contact TEXT, payout_account TEXT,   -- provider account id
  state TEXT NOT NULL CHECK (state IN ('applied','active','suspended')), created_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_marketplace.listings (             -- lst_…; one row per listing id and source
  id TEXT PRIMARY KEY, slug TEXT NOT NULL, source TEXT NOT NULL, partner_id TEXT, manifest JSONB NOT NULL, revision INT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('draft','in_review','listed','suspended','retired')),
  signing_secret_ref TEXT, partner_token_hash BYTEA, commission_bps INT NOT NULL DEFAULT 0 CHECK (commission_bps BETWEEN 0 AND 5000),
  conformance JSONB, conformance_failed_days INT NOT NULL DEFAULT 0, search TSVECTOR, UNIQUE (source, slug));
CREATE TABLE p_marketplace.installations (        -- pin_…; a workspace's relation to a listing
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, listing_id TEXT NOT NULL, billing TEXT NOT NULL CHECK (billing IN ('invoice','direct')),
  onboarding_token_ref TEXT, share_identity BOOLEAN NOT NULL DEFAULT false, UNIQUE (workspace_id, listing_id));
CREATE TABLE p_marketplace.addons (               -- state beside the H01 resource row (kind addon)
  resource_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT NOT NULL,
  installation_id TEXT NOT NULL, listing_id TEXT NOT NULL, plan TEXT NOT NULL, region TEXT, preview_of TEXT,
  phase TEXT NOT NULL CHECK (phase IN ('provisioning','ready','degraded','suspended','deprovisioning','gone')),
  span_id TEXT, partner_status JSONB, ready_at TIMESTAMPTZ, deprovision_requested_at TIMESTAMPTZ, last_seen TIMESTAMPTZ);
CREATE TABLE p_marketplace.usage_records (        -- aur_…; the partner's feed before it becomes UsageEvents
  id TEXT PRIMARY KEY, resource_id TEXT NOT NULL, dimension TEXT NOT NULL, period_start TIMESTAMPTZ NOT NULL,
  period_end TIMESTAMPTZ NOT NULL, quantity NUMERIC NOT NULL, amount_micro_usd BIGINT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('accepted','refused','billed')), reason TEXT, UNIQUE (resource_id, dimension, period_start));
CREATE TABLE p_marketplace.statements (           -- pst_…; per partner or publisher and period
  id TEXT PRIMARY KEY, payee_kind TEXT NOT NULL CHECK (payee_kind IN ('partner','publisher')), payee_id TEXT NOT NULL,
  period DATERANGE NOT NULL, collected BIGINT NOT NULL, refunded BIGINT NOT NULL, commission BIGINT NOT NULL, payable BIGINT NOT NULL,
  lines JSONB NOT NULL, signature BYTEA NOT NULL, UNIQUE (payee_kind, payee_id, period));
CREATE TABLE p_marketplace.payouts (              -- pyo_…
  id TEXT PRIMARY KEY, statement_id TEXT NOT NULL UNIQUE, amount BIGINT NOT NULL, due_at TIMESTAMPTZ NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('scheduled','sent','failed','held','as_credit')), provider_ref TEXT, error TEXT);
CREATE TABLE p_marketplace.publishers (           -- pub_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL UNIQUE, name TEXT NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('author','maintainer')),
  payout_account TEXT, repositories JSONB NOT NULL DEFAULT '[]',     -- [{url, proven_at, lost_at}]
  state TEXT NOT NULL CHECK (state IN ('applied','active','suspended')), terms_accepted_at TIMESTAMPTZ);
CREATE TABLE p_marketplace.attributions (         -- one row per attributed service
  service_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, template_id TEXT NOT NULL, author_id TEXT, maintainer_id TEXT,
  since TIMESTAMPTZ NOT NULL, until TIMESTAMPTZ NOT NULL, ended_reason TEXT);       -- until = since + 12 months, or eject
CREATE TABLE p_marketplace.earnings (             -- ern_…
  id TEXT PRIMARY KEY, publisher_id TEXT NOT NULL, period DATERANGE NOT NULL, template_id TEXT NOT NULL, role TEXT NOT NULL,
  base BIGINT NOT NULL, share_bps INT NOT NULL, amount BIGINT NOT NULL, services INT NOT NULL, UNIQUE (publisher_id, period, template_id, role));
CREATE TABLE p_marketplace.mail_reputation (      -- per sending domain: rolling counts and the pause
  domain_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, sent INT NOT NULL, bounced INT NOT NULL, complained INT NOT NULL,
  paused_at TIMESTAMPTZ, acknowledged_by TEXT);
CREATE TABLE p_marketplace.suppressions (domain_id TEXT, address_hash BYTEA, reason TEXT, at TIMESTAMPTZ, PRIMARY KEY (domain_id, address_hash));

-- p_registrar
CREATE TABLE p_registrar.contacts (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, sealed BYTEA NOT NULL,  -- dmc_…; registrant data, sealed
  provider_ref TEXT, verified_at TIMESTAMPTZ);
CREATE TABLE p_registrar.registrations (          -- dmr_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, name TEXT NOT NULL UNIQUE, provider TEXT NOT NULL, contact_id TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('pending','active','expiring','grace','redemption','transferring','gone')),
  expires_at TIMESTAMPTZ, auto_renew BOOLEAN NOT NULL DEFAULT true, locked BOOLEAN NOT NULL DEFAULT true, privacy BOOLEAN NOT NULL DEFAULT true,
  zone_ref TEXT, domain_id TEXT, last_charge_ref TEXT, program_id TEXT);

-- p_commitments
CREATE TABLE p_commitments.tiers (id TEXT PRIMARY KEY, name TEXT NOT NULL, targets JSONB NOT NULL,  -- {critical:{minutes,hours},…}
  hours TEXT NOT NULL, uptime_bps INT, channels TEXT[] NOT NULL, position INT NOT NULL, active BOOLEAN NOT NULL DEFAULT true);
CREATE TABLE p_commitments.commitments (          -- cmt_…; a workspace on a tier
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, tier_id TEXT NOT NULL, starts_at TIMESTAMPTZ NOT NULL, credits_from TIMESTAMPTZ NOT NULL,
  ends_at TIMESTAMPTZ, span_id TEXT);              -- one open row per workspace (partial unique index)
CREATE TABLE p_commitments.requests (             -- srq_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, tier_id TEXT NOT NULL, severity TEXT NOT NULL CHECK (severity IN ('critical','high','normal')),
  subject TEXT NOT NULL, body TEXT NOT NULL, resources TEXT[] NOT NULL DEFAULT '{}', bundle_id TEXT, opened_by TEXT NOT NULL,
  opened_at TIMESTAMPTZ NOT NULL, due_at TIMESTAMPTZ, first_reply_at TIMESTAMPTZ, missed BOOLEAN NOT NULL DEFAULT false,
  state TEXT NOT NULL CHECK (state IN ('open','answered','closed')));
CREATE TABLE p_commitments.covered (resource_id TEXT, route TEXT, check_id TEXT NOT NULL, workspace_id TEXT NOT NULL, PRIMARY KEY (resource_id, route));
CREATE TABLE p_commitments.uptime_credits (       -- ucr_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, resource_id TEXT NOT NULL, period DATERANGE NOT NULL, total_minutes INT NOT NULL,
  down_minutes INT NOT NULL, availability_bps INT NOT NULL, band TEXT NOT NULL, base BIGINT NOT NULL, credit BIGINT NOT NULL,
  evidence JSONB NOT NULL, ledger_ref TEXT, state TEXT NOT NULL CHECK (state IN ('computed','applied','disputed','adjusted')),
  UNIQUE (resource_id, period));

-- p_compliance
CREATE TABLE p_compliance.profiles (id TEXT PRIMARY KEY, name TEXT NOT NULL, controls TEXT[] NOT NULL, builtin BOOLEAN NOT NULL);
CREATE TABLE p_compliance.workspaces (workspace_id TEXT PRIMARY KEY, profile_id TEXT NOT NULL, enabled_by TEXT NOT NULL,
  enabled_at TIMESTAMPTZ NOT NULL, disabled_at TIMESTAMPTZ);
CREATE TABLE p_compliance.states (workspace_id TEXT, control TEXT, state TEXT NOT NULL CHECK (state IN ('met','failing','not_applicable')),
  since TIMESTAMPTZ NOT NULL, evidence JSONB NOT NULL, finding_id TEXT, PRIMARY KEY (workspace_id, control));
CREATE TABLE p_compliance.history (workspace_id TEXT, control TEXT, state TEXT, at TIMESTAMPTZ, evidence_hash BYTEA);   -- kept 3 years
CREATE TABLE p_compliance.label_statements (target_id TEXT, profile_id TEXT, stated_by TEXT, stated_at TIMESTAMPTZ, kind TEXT, -- staff | workspace
  PRIMARY KEY (target_id, profile_id));
CREATE TABLE p_compliance.bundles (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, period TSTZRANGE NOT NULL,   -- cev_…
  object_key TEXT NOT NULL, sha256 BYTEA NOT NULL, signature BYTEA NOT NULL, created_by TEXT);
```

## 2. Contracts

- **`crates/contracts/addons`** (T1): `ProvisionRequest { resource, installation, plan, region, environment_kind,
  options, idempotency_key }`, `Provisioned { variables: Vec<AddonVar { name, value: Plain | Secret } > }`,
  `AddonState { phase, message?, variables_changed }`, `SsoGrant { post_url, token }`, `Plan`, errors
  `PlanRefused | RegionRefused | Unavailable { retry_after } | Rejected { reason }`. Registry `AddonProviders` keyed by
  the listing's `endpoints.kind` (`http` default, `fake`, or a plugin id for an in-process first-party service).
- **`crates/contracts/registrar`** (T1): spec decision 25's trait; `Availability`, `Registration { name, expires_at,
  state }`, `Contact` (sealed by the caller), errors `Taken | PremiumNotOffered | TldNotOffered | ContactUnverified |
  TransferPending { until } | Unavailable`. `registrar-fake`: a scripted registry with a clock, grace and redemption.
- **`crates/contracts/compliance`** (T1): `Control { id, title, enforcement: Set | Refuse | Watch }`; slot
  `ComplianceControls { describe() → Vec<Control>; enforce(cx, workspace, control) → Changed; check(cx, workspace,
  control) → ControlState { state, evidence }; guard(cx, action) → Result<(), Refusal { control, reason }> }`. Owning
  plugins register; `compliance` holds no control logic of its own except C16. `compliance-fake` controls for tests.
- **`crates/contracts/payments`** (additive): `connected_account_link(cx, payee) → Url`, `payout(cx, account, amount,
  currency, reference) → PayoutRef`, `payout_status`; defaults `Unsupported`. `payments-fake` records payouts and can
  fail them.
- **`crates/contracts/billing`** (H24, additive): the five meters with `cost_basis` (`time` or `cost`); `Ledger::
  credit(workspace, amount, reason: uptime, reference)`; `Quotas` specs of decision 45.
- **Partner documents:** `docs/partners/openapi.yaml` (both directions of the partner API v1), `ever-addon.v1.schema.
  json`, the reference partner server `tools/addon-reference` (Rust, used by conformance and by partners as a sample).

## 3. Programs, consumers, schedules (H02)

| Program | Steps |
|---|---|
| `marketplace.provision` | quota and cap → installation `PUT` (first use) → `provision` (wait or poll ≤ 15 min) → store outputs (H09) → attach references → open the `AddonHours` span → `ready` |
| `marketplace.update` / `.rotate` | plan check (environment kind) → provider call → outputs → redeploy on change (H09) → close and reopen the span on a plan change |
| `marketplace.deprovision` | mark requested, close the span → detach references → `deprovision` (retry 7 days) → `gone`, or `NeedsHuman` |
| `marketplace.settle` | (period close, after H24's statement) per partner: collected on paid invoices − refunds − commission → signed statement → payout scheduled +30 days; per publisher: earnings → statement → payout or credit |
| `registrar.register` / `.renew` / `.transfer` | spec decisions 27–28; compensation: refund line, release name |
| `commitments.settle` | per covered resource: minutes, down minutes by cause → band → credit → ledger |
| `compliance.enable` / `.check` | dry run → enforce `Set` controls → write states; hourly and on events: `check` every control, open or resolve findings |
| `compliance.export` | collect states, snapshots, audit extract, proofs → archive → sign → object storage |

Consumers: `resource.created|deleted` (previews: own add-on, cleanup); `billing.invoice.paid|refunded`
(settlement inputs); `catalog.service.deployed|ejected` (attributions); `observe.uptime.sample` and outage events with
`cause` (down minutes); `appmail.bounced|complained` (reputation); `sources.push` on a listing source (sync). Schedules:
`marketplace.reconcile` (5 min, degraded add-ons), `marketplace.conformance.nightly`, `marketplace.maintainers.verify`
(weekly), `registrar.expiry` (daily), `commitments.timers` (1 min, due requests), `compliance.check` (hourly).

## 4. Edge, agent and other plugin changes

No agent or edge change. `billing` registers the meters and the "Add-ons" group; `appmail` asks slot `MailGuard`
(`marketplace`) before a send on the hosted transport; `observe` adds `cause` to outage events and accepts system
checks owned by another plugin; `resources` placement reads `require_labels`; each plugin of decision 41 registers its
controls; `domains` accepts `proven_by: registrar`.

## 5. Frontend

`packages/plugins/marketplace`: Marketplace gallery (shelf beside the catalog), listing page (plans, regions, what
is shared), add-on page (state, variables by name, plan change, open dashboard, usage), Publisher pages (templates,
metrics, earnings, payouts), staff review queue. `packages/plugins/registrar`: search and buy flow, registration
page. `packages/plugins/commitments`: tiers, requests, uptime and credits. `packages/plugins/compliance`: enable
dialog with the dry run, checklist, findings, evidence export.

## 6. Tests

- **Unit:** manifest schema and signature; plan-per-environment resolution; usage line validation; statement
  arithmetic in minor units (property tests: no float, sums match invoices); share exclusions; availability bands;
  timer due times across business hours and time zones; control state transitions; EPP frame encoding.
- **Integration (real Postgres):** every program on `addon-fake`, `payments-fake`, `registrar-fake`, `dns-fake`, H16
  and H24 fixtures, `compliance-fake`; outage and retry profiles; refunds and clawbacks; billing off.
- **Conformance:** `addon-conformance` on fake and on `addon-http` ↔ `tools/addon-reference`; `registrar-conformance`
  on fake and on `registrar-epp` against a local EPP test server; `payments` conformance grows payout cases.
- **E2E (constitution VII: billing and webhook signatures are mandatory):** scenario 1 through the console; a
  preview with its own add-on; settlement with a refund; buying a domain; a tier purchase, an outage and its credit;
  enabling compliance mode and exporting evidence; partner endpoint with a bad signature (control: a good one).
- **Load:** settlement over 1 M usage lines < 5 min; the usage feed at 200 lines per second; listing search p99 < 50 ms.

## 7. Phases

| Phase | Content | Exit |
|---|---|---|
| 1 | contract, fake, reference partner, kind `addon`, programs, variables, per-environment plans, sign-on | scenarios 1–3 |
| 2 | meters, usage feed, statements, payouts, listing review, sources for self-hosted installs | A-H53-6 to -9 |
| 3 | publishers, attribution, earnings, maintainer proof | scenario 4 |
| 4 | `registrar` and the mail product | scenario 5, A-H53-14 |
| 5 | `commitments` | scenario 6 |
| 6 | `compliance` | scenario 7 |
