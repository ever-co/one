# Spec H24: Billing and quotas for hosting — meters by time, spans, rate card, quotas, spend caps, the usage page

**Parents:** [spec 001](../001-platform/spec.md) D18 and spec 013 (bill by time wherever a charge can logically be
time-based, and charge nothing else); [target architecture](../hosting/01-target-architecture.md) §10 and §13;
[H03](../024-compute-targets/spec.md) decision 6 (platform targets offered by `target_offers`); D-H0
([H01](../022-resource-model/spec.md) §0).

---

## 1. What this adds

| Piece | Where |
|---|---|
| **Hosting meters**, all by time except AI and egress, which pass through at cost | `crates/contracts/billing` `Meter` (additive) |
| **Billing spans**: a time range per billable subject, rolled into hourly usage events | `Spans` slot in the billing contract; `p_billing.spans` |
| **A versioned rate card** and a public catalogue | `p_billing.rate_card`; `GET /v1/billing/catalogue` |
| **Quotas**: declared by plugins, limits per plan and standing tier, staff overrides, atomic reservations | `Quotas` slot; `p_billing.quota_*` |
| **Spend caps** for hosting: pause semantics, 90 % alert, optional hard cap, project budgets | `billing` plugin |
| **The usage page**: by meter, project, resource, environment and day; forecast; open spans; quotas; statements | `packages/plugins/billing` |
| **Signed usage statements** and the settlement seam for a later provider | `billing`; the existing `payments` contract |

## 2. User scenarios

1. **The month's invoice shows hosting (P1).** A Pro workspace has two BYO servers, one attached cluster
   with three nodes, two builders and a staging app on Ever-managed shared capacity. The usage page lists node time,
   the cluster's control-plane line, builder hours and the shared-capacity replica minutes, each with quantity, rate and
   amount; the closed period's lines match the provider invoice to the cent rule of spec 013. *Test:* e2e with
   `payments-fake` and a fake clock over one period.
2. **A price changes mid-period (P1).** Staff record a new provider price for size `cx32` from the 15th; hours before
   use the old rate, hours after the new one; the closed period keeps both rate ids. *Test:* fake clock.
3. **A quota stops the 33rd vCPU (P1).** A verified workspace at 32 shared vCPU scales `web` from 4 to 8 replicas of
   `s-1`: refused with `quota_exceeded` naming the key, limit, use and how to raise it; nothing running changes.
   *Test:* concurrent scale requests never exceed the limit.
4. **The spend cap pauses new work, not running work (P1).** At 100 % of a $100 cap, a new build and a deploy are
   refused; a rollback and a scale-down succeed; every running app keeps serving. *Test:* gate matrix; fake target
   counts zero stops.
5. **A hard cap (P2).** A workspace chose `hard` for non-production: 24 h after reaching the cap (notices at 0, 12 and
   23 h) its staging workloads on Ever-managed capacity scale to zero; raising the cap restores the previous replica
   counts. *Test:* fake clock; program compensation.
6. **What is billing right now? (P2).** The usage page lists open spans ("3 replicas `s-1`, staging/web, since 09:12")
   and the month-end forecast. *Test:* forecast arithmetic against a fixture.

## 3. Decisions

### 3.1 Meters

1. **Unchanged:** `RunnerSeconds` (consoles, tasks and, from H11 decision 34, builds on Ever-managed builder machines:
   machine time), `HostingMinutes` (Zero sites), `BuilderSeconds` ($0.10 per active builder hour, Hobby's one builder
   free: spec 013's builder time is people's active time, never builds), `ByoServerMinutes` ($3 per BYO server per
   730-hour month while online), `ControlPlaneCents` (BYO cloud and Kubernetes clusters: spec 013 decision 8's formula,
   $10 minimum per cluster per period), `AiCostMicroUsd` (at cost). Attached Kubernetes clusters use cluster key
   `k8s:<target id>` (spec 013 decision 8); their node count comes from H07's producer.
2. **`NodeMinutes`** becomes the machine time of a **Ever-managed dedicated node**, priced per size and location from
   the rate card (`detail` = size key) **at cost**; the installation `node_minutes` rate stays the fallback for a size
   without a row.
3. **New meters** (time-based unless stated):

| Meter (wire name) | What | Price | Producer |
|---|---|---|---|
| `WorkloadMinutes` (`workload_minutes`) | a process replica scheduled on Ever-managed **shared** capacity, per size class | at cost of the share (decision 9) | `compute` (platform targets, from observed replicas) |
| `ManagedNodeFeeMinutes` (`managed_node_fee_minutes`) | "node under management" for an Ever-managed dedicated node outside a cluster (cluster nodes pay through `ControlPlaneCents`, H28) | $3 per 43,800 min, the BYO rate | `compute` |
| `VmVcpuMinutes`, `VolumeGibHours` | adopted from H31 decision 50 (volumes of every kind reuse `VolumeGibHours`) | at cost | H31, H13 |
| `ObjectGibHours` (`object_gib_hours`) | object storage on Ever-managed storage: backups (H15), the built-in registry (H11), recordings (H18) | at cost | each owner, from daily size samples |
| `SnapshotGibHours`, `Ipv4Hours` | adopted from H32 decision 34 (VM volume snapshots; public and floating IPv4 per hour held) | at cost | H32 |
| `CiRunnerVcpuMinutes` (`ci_runner_vcpu_minutes`) | adopted from H33 decision 25: CI runner time (the "runner minutes" of H33) | at cost | H33 |
| `EgressBytes` (`egress_bytes`), shared with H32 and H34 | bytes leaving Ever-managed capacity beyond the provider's included allowance, plus traffic One itself carries (relay tunnels H06, file transfers and forwards H18, volume moves H13) | provider cost per GiB, an at-cost rate-card row (zero inside the allowance) | `compute` (provider traffic counters, H27), H32 NIC counters, relay, `console` |

3a. **Builds are runner machine time:** a build on an Ever-managed builder is `RunnerSeconds` (H11 decision 34, detail
   `builder:<size>`, at the builder class's rate-card row); builds on the workspace's own nodes or clusters add
   nothing. There is no separate build meter and no "builder time" for builds. Load balancers bill
   as the VM time of their instances (H32); KMS is not metered, only bounded by H34's quotas (keys and operations are
   not time).
4. **No database meter** (Q-H24-4): a database on shared capacity is `WorkloadMinutes` of its class plus
   `VolumeGibHours`; on a dedicated node it is inside the node's machine time; on BYO targets it costs nothing extra.
5. **Billing refuses at boot** an AI rate ≠ 1 and any flat plan price, and refuses an `EgressBytes` row that is not at
   cost (decision 8's validator). Storage is GiB × time, so it stays a time meter; egress is not time-based, so it is
   only passed through at provider cost, never priced above it (spec 001 D18; Q-H24-2).

### 3.2 Spans and the rate card

6. **Spans** (`p_billing.spans`): `(workspace, meter, subject, class, location, quantity, attribution, span tstzrange,
   open_key)` with `EXCLUDE USING gist (subject WITH =, meter WITH =, span WITH &&)` (`btree_gist`, a trusted extension)
   so a subject is never billed twice for the same time. The contract's `Spans` slot gives producers `open(key, …)` and
   `close(key, at)`, both idempotent by `open_key`; a quantity or class change closes one span and opens the next at the
   same instant. Without the `billing` plugin the slot does nothing (self-hosting stays free, R5).
7. **Roll-up:** the hourly job `billing.spans.roll` turns each span-hour into one `UsageEvent` (id `span:<span id>:
   <hour>`, quantity = minutes × quantity, rounded up to the minute per span-hour), so dedupe, spend, the cap, Stripe
   meter events and period close work unchanged. Before every close, cancel or team deletion the open spans are rolled
   up to that instant (spec 013 decision 14's rule). H31's own spans may move onto this slot; their usage ids
   (`vm:<span>:<hour>`) stay valid.
8. **Rate card** (`p_billing.rate_card`): `(meter, class, location, micro_usd, per, active_from, source, cost_basis)`;
   at most one active row per (meter, class, location); a price change adds a row; each span-hour is priced by the row
   active at that hour, and closed periods keep the rate ids they used. Existing `Rates` config values become rows with
   `source = operator` at boot. At-cost rows carry `cost_basis` (provider price id, currency rate date, the divisor) and
   the validator refuses a row above its computed cost: no markup, no cut (constitution III).
9. **Shared capacity classes** (Q-H24-10): `s-0.25` (0.25 vCPU, 512 MiB), `s-0.5` (0.5, 1 GiB), `s-1` (1, 2 GiB), `s-2`
   (2, 4 GiB), `s-4` (4, 8 GiB), `s-8` (8, 16 GiB); rate = vCPU × (pool node monthly price ÷ sellable vCPU of that node)
   ÷ 43,800 per minute, set by staff from the pool's provider price (H31 decision 51's method).
10. **Public catalogue:** `GET /v1/billing/catalogue` (no sign-in, cached 5 min) lists plans with inclusions, every
    active rate with `active_from`, the classes and the at-cost note (spec 001 D18: machine time from a public
    catalogue). H27 and H31 feed rows through `billing.rates.set` (staff, `admin:billing`) or a provider price sync.

### 3.3 Quotas

11. **Declared by plugins:** the `Quotas` slot takes `QuotaSpec { key, unit, description, kind: count|amount|setting,
    defaults: by plan × tier, counter }` at `init`; `counter` is the declaring plugin's own count function. Calls:
    `reserve(workspace, key, delta, idempotency_key)` (a row lock on `p_billing.quota_usage`, compared with the limit),
    `release(…)`, `limit(workspace, key)`. A daily reconcile compares reservations with each plugin's counter, fixes
    drift and reports it. Without `billing`, limits come from plugin config defaults (H31's fallback).
12. **Standing tiers** (derived every time, never stored: R32): `new` (no payment method), `carded` (a payment method,
    no paid invoice), `verified` (a paid invoice or ≥ $10 of credit drawn), `trusted` (a staff flag). Tiers matter only
    for keys that spend Ever's money (managed capacity, VMs).
13. **Initial limits** (Hobby / Pro / Enterprise; managed keys by tier new / carded / verified, `trusted` = staff):

| Key | Limit |
|---|---|
| `projects`, `resources`, `environments.per_project` | 10 / 200 / 2,000; 50 / 2,000 / 20,000; 5 / 25 / 100 |
| `servers` (BYO), `clusters` (BYO), `pools` (H26) | 1 / 100 / 1,000; 0 / 10 / 100; 0 / 10 / 100 |
| `domains`, `previews.concurrent` (H12), `builds.concurrent` (Ever builders, H11) | 5 / 200 / 2,000; 2 / 50 / 500; 1 / 4 / 20 |
| `relay.gib_per_month` (H06 tunnels), `env.cpu_millis`, `env.memory_mib`, `env.storage_gib` (per environment, no default; H07 renders them as `ResourceQuota`) | 10 / 100 / 1,000; set by admins |
| `managed.vcpu`, `managed.memory_gib`, `managed.nodes` | 0 / 8 / 64; 0 / 16 / 128; 0 / 1 / 10 |
| `vms.vcpus`, `vms.count`, `vms.volume_gib` (H31) | 0 / 16 / 64; 25; 2,048 |
| `observe.alert_rules`, `observe.uptime_checks`, `observe.series` (H16) | 10 / 200 / 2,000; 5 / 100 / 1,000; 2,000 / 50,000 / 500,000 |
| `logs.retention_days`, `logs.lines_per_minute`, `metrics.minute_retention_days`, `events.retention_days` (H16) | 14 / 30 / 90; 6,000 / 60,000 / 600,000; 7 / 14 / 30; 90 / 90 / 365 |
| `notifications.channels`, `notifications.rules` (H17) | 5 / 50 / 500; 10 / 100 / 1,000 |
| `console.terminals`, `console.recording_retention_days` (H18) | 2 / 20 / 100; 30 / 90 / 365 |

14. **Hobby includes one BYO server** (Q-H24-5): `byo_servers` joins Hobby's features with `servers` = 1 and
    `ByoServerMinutes` 43,800 included per period, so a first deploy needs no card (H25 onboarding).
    Keys declared by other specs keep the defaults those specs set (`ci.concurrent_vcpus` 64 (H33), 100 buckets and
    1 TiB (H34), H32's network keys, 20 per-tenant installs per workspace (H20)).
15. **Behaviour:** a refused reservation answers `409 quota_exceeded` with `key`, `limit`, `used`, `tier` and how to
    raise it; quotas never stop, scale down or delete what runs. 80 % emits `quota.near`, 100 % `quota.reached` (H17).
    Staff override a key per workspace (`admin:billing`, audited); workspace admins may set a lower per-project limit.

### 3.4 Spend caps and lapse

16. **Kept:** the per-workspace cap (default $100, `billing:manage`), the 75 % alert and `PausedByCap` (R34). New: a
    90 % alert (`billing.cap_90`); `spend()` counts open spans up to now, so a pause is not an hour late.
17. **Pause for hosting** (R34, R152 generalised: running resources keep running on every target): refused — builds on
    Ever builders (`TaskStart`, exists, as H11 asks it), new deployments (`GatedAction::Deploy`, exists), new or larger use of
    Ever-managed capacity (new `GatedWork::ManagedCapacity`), new managed nodes and VMs (`ManagedServer`, H31
    `VmCreate`), new BYO servers and clusters (`ByoMeter`, `ByoCloud`); allowed — rollbacks and repoints, restarts,
    scale-downs, deletes, exports, logs, terminals, reads. BYO metering stops while paused (R34); Ever-managed machine
    time keeps accruing unless the hard cap acts.
18. **Hard cap (opt-in, Q-H24-7):** `cap_mode = hard` with `hard_scope = non-production | all`. When the pause has lasted
    24 h (notices at 0, 12 and 23 h), program `billing.hard_cap` scales in-scope Ever-managed workloads to zero and stops
    in-scope managed nodes and VMs (never deletes; volumes and backups stay and accrue at cost); raising the cap or
    paying restores the recorded replica counts (the program's compensation step).
19. **Project budgets** (`p_billing.budgets`): a monthly amount per project with alert thresholds (default 50/80/100 %),
    alert-only (`budget.threshold`, H17); attribution comes from usage lines (decision 21).
20. **Lapse** (Q-H24-8; R126: restrictions only on `canceled`): BYO targets are untouched (agents keep running what
    they last applied, H04 decision 12; management actions need a plan again). Ever-managed workloads stop 7 days after
    cancellation (notices on days 0, 3 and 6); their data (volumes, databases, backups) is kept 30 days with an export
    offered in spec 019's format, then destroyed only after a verified export or after day 30 with two more notices.

### 3.5 Attribution, the usage page and statements

21. **Attribution:** `p_billing.usage` gains nullable `project_id`, `environment_id`, `resource_id`, `class`, `rate_id`,
    `tenant_ref` (H20), filled from spans and producers; old rows stay as they are. The payer is the workspace that owns
    the subject; H20 decides which workspace owns a tenant instance.
21a. **Per-tenant cost:** `billing.usage.get`, its export and the usage page group by `tenant_ref`, so an
    app vendor's workspace sees what each tenant instance costs (machine time, storage, egress); billing the vendor's
    own customers stays outside One (§6), and settlement through another provider stays a provider change (decision 25).
22. **The usage page** (`packages/plugins/billing`, Team → Billing & usage): period total, cap bar with 75/90/100 %
    marks, forecast, credit balance; lines by meter (quantity, included, unit price, amount); breakdown by project,
    environment, resource and day (stacked chart); top consumers; open spans; quotas (used, limit, tier, how to raise);
    budgets; cap and cap mode; the rate card; closed periods with statements; CSV/JSON export. Live on topic
    `billing:<workspace>` with one coalesced `usage.updated` per minute.
23. **Forecast:** month-end = spend so far + each open span × hours left in the period × its current rate + 7-day
    trailing averages of builder time, build runner time, AI and egress × days left; shown as an estimate with its
    formula.
24. **Signed statements:** at period close `billing` writes a `UsageStatement` (lines with attribution, rate ids,
    totals, period, workspace) signed with Ed25519 (`ONE_BILLING_STATEMENT_KEY`, the `CostStatement` pattern of spec
    018), downloadable as JSON and CSV. Platform callers keep their at-cost `CostStatement`s unchanged.
25. **Settlement seam (Q-H24-1):** One's ledger stays the record of credit (R125) and `payments-stripe` the provider. A
    later settlement service is a new provider of the existing `payments` contract that consumes the signed statements:
    a provider change, not a rewrite (architecture §13).

### 3.6 Surfaces

26. **Actions** (REST, CLI, MCP, assistant, console; permissions `billing:read`, `billing:manage`, staff
    `admin:billing`): `billing.usage.get|export`, `billing.forecast.get`, `billing.spans.list`, `billing.quotas.list`,
    `billing.quotas.override` (staff), `billing.budgets.create|update|delete`, `billing.cap.set` (the existing route as an
    action), `billing.cap_mode.set`, `billing.catalogue.get` (public), `billing.rates.set` (staff),
    `billing.statements.list|get`. CLI `ever-one billing usage|forecast|spans|quotas|budgets|cap|statements|rates`.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/billing` | T1 | meters (decision 3), `GatedWork::ManagedCapacity`, `Spans` slot, `Quotas` slot + `QuotaSpec`, `Tier` |
| `crates/plugins/billing` | T4 | spans, roll-up, rate card + validator, catalogue, quotas, tiers, 90 % alert, hard cap, budgets, attribution, forecast, statements, lapse program |
| `crates/plugins/compute` | T4 | spans for `WorkloadMinutes`, `NodeMinutes` (by size), `ManagedNodeFeeMinutes`; provider egress; quota declarations |
| `crates/plugins/{logs,observe,notifications,console}` | T4 | quota declarations of H16–H18 keys |
| H11, H13, H15, H31–H34 producers | T4 | `RunnerSeconds` for builds (H11), spans for `VolumeGibHours`, `ObjectGibHours`, VM, snapshot, IPv4 and CI runner meters (each in its own spec) |
| `packages/plugins/billing` | — | usage page, quotas, budgets, statements, cap mode |

## 5. Acceptance criteria

- **A-H24-1** Every existing billing test passes unchanged (spec 004 and 013 suites, Stripe test mode where configured).
- **A-H24-2** Spans roll into usage exactly once across a job killed mid-roll; the exclusion constraint refuses an
  overlapping span (control: adjacent spans are accepted).
- **A-H24-3** A mid-period price change prices each hour by the active row; closed periods keep their rate ids.
- **A-H24-4** Boot refuses a non-1 AI rate and any at-cost row (managed machines, classes, storage, `EgressBytes`)
  above its cost basis (control: a row equal to its basis loads).
- **A-H24-5** 50 concurrent reservations never exceed a limit (control: the same test without the row lock exceeds it);
  the daily reconcile fixes planted drift.
- **A-H24-6** Tiers derive from provider state and ledger facts and are never stored (column scan; control: the staff
  `trusted` flag is found as the only stored tier input).
- **A-H24-7** The pause matrix of decision 17 holds; no running workload is stopped by a pause (fake target counts
  zero stops); BYO metering stops while paused.
- **A-H24-8** The hard cap acts only after 24 h, only in scope, and restores replica counts when the cap is raised.
- **A-H24-9** Usage lines carry attribution; the usage page's per-project sums equal the period total.
- **A-H24-10** Forecast and statement arithmetic match fixtures; statements verify with the public key and fail when a
  line is altered.
- **A-H24-11** The public catalogue answers without sign-in and lists every active rate.
- **A-H24-12** The lapse program follows decision 20 under the fake clock and destroys nothing without a verified export
  or day 30 (control: a workspace with a verified export is cleaned up on schedule).
- **A-H24-13** Usage queries for a workspace with 5,000 resources × 30 days on the seeded corpus: p99 ≤ 200 ms.
- **A-H24-14** Every action is reachable from REST, CLI and MCP (surface parity).
- **A-H24-15** Usage of two H20 tenant instances of one app carries their `tenant_ref`s, and the per-tenant sums equal
  the app's total (decision 21a; control: a `global` app's lines carry none).

## 6. Not in this spec

Taxes and VAT (not decided); the Stripe lifecycle (spec 004); discount codes (not planned); billing an app vendor's own
customers (H20 attribution is the seam; a later spec); provider price catalogues and traffic counters (H27); the
producers of VM, volume, build and storage usage (H31, H13, H11, H15); cluster node counting (H07); the CI runner
meter's producer (H33); public IPv4 and floating address prices (H32, through this rate card); selling machine time on
Ever Now; a further settlement provider (after Q-H24-1); the hosted installation at `one-app.ever.co` (a hosted control
plane where customers bring their own servers or use Ever-managed capacity).

## 7. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H24-1 | Settlement: One's own ledger or another provider | One's ledger and Stripe; signed statements and the `payments` contract are the seam for a further `payments-*` provider. |
| Q-H24-2 | Storage and egress pricing | Storage: GiB-hours at provider cost. Egress: `EgressBytes` at provider cost beyond the included allowance (H32, H34 agree). |
| Q-H24-3 | The management fee on an Ever-managed dedicated node | Charged ($3, `ManagedNodeFeeMinutes`) on top of machine time at cost: the same "node under management" line as BYO. |
| Q-H24-4 | A separate database-time meter | None: workload or machine time covers it; BYO databases cost nothing extra. |
| Q-H24-5 | BYO servers on Hobby | One, so the first deploy needs no card. |
| Q-H24-6 | Ever-managed capacity without a payment method | None (`new` tier 0); `carded` 8 vCPU, `verified` 64. |
| Q-H24-7 | Hard cap | Off by default; when chosen, scope `non-production`. |
| Q-H24-8 | Lapse of Ever-managed resources (constitution III's "touch only platform rows" cannot hold for Ever's machines) | Stop after 7 days, keep data 30 days with export, destroy only after a verified export or day 30. |
| Q-H24-9 | Where One's prices are set | In spec 013 and the rate card (decisions 8 and 9). |
| Q-H24-10 | Shared classes and their 2 GiB-per-vCPU shape | As decision 9 says. |
| Q-H24-11 | The meter for builds | Runner machine time on the existing `RunnerSeconds` (H11 decision 34); no build meter. |

## 8. Constitution check

I (the billing contract grows slots; producers stay in their plugins; no sibling edges) ✓ · II (no new dependency;
`btree_gist` is PostgreSQL contrib) ✓ · III (time only; AI and egress passed through at cost; no flat price, seat fee or
markup; running resources survive a pause; lapse is Q-H24-8) ✓ · IV (usage page live) ✓ · V (A-H24-13) ✓ · VI ✓ · VII
(e2e on money with controls) ✓ · VIII (without `billing` nothing is metered and quotas use plugin defaults) ✓ · IX
(A-H24-14) ✓ · XI ✓ · XII ✓ · XIII (D-H0; spec 013 behaviour unchanged) ✓.
