# Spec 013: Time billing for builders and BYO control planes (D18)

**The rule (spec 001 D18).** Wherever a charge can logically be billed per unit of time, it is billed by time; every other charge is removed. So:
1. seats are charged by the minute of active use, as compute is;
2. the BYO control plane is charged per unit of time as well;
3. there are no percentages: no top-up fee, no markup, no flat plan price.

**Parent:**
- [spec 001](../001-platform/spec.md): D18, US7, FR-009, FR-010; [rules](../001-platform/rules.md) R5, R25, R30–R34, R120, R123–R125.
- [spec 004](../004-commerce/spec.md): commerce. Its decisions 17 and 18 point here.
- [Constitution](../../.specify/memory/constitution.md) principle III.

---

## 1. The charges

| Charge | How it is billed |
|---|---|
| Builders | $0.10 per active builder hour, metered per minute, with no monthly cap. Viewers are free, members are unlimited, and Hobby's one builder is free. |
| Plan price | None. The Pro and Enterprise Stripe Prices are the metered builder-time Price. |
| BYO server (`kind='byo'`) | Exactly $3 per 730-hour month, by the online minute. |
| BYO cloud (`kind='cloud'`) | $3 per node per month, metered to the minute and shown in node-hours, with a minimum of $10 per connected cloud per billing period (decision 9). |
| BYO Kubernetes | Priced and gated like a cloud. The billing path is ready (cluster key `k8s:<id>`); nothing produces its usage, because the cluster surface does not exist (R120). |
| Top-ups | At face value, with no fee. |
| AI | At cost (rate 1). Billing refuses any other rate. AI that runs on Ever-hosted machines would be billed as their machine time; Ever One has no hosted inference. |
| Spend cap | $100 by default, alert at 75%, across every meter, builder time and the control-plane charge included. |

Also part of the model, and not changed by this spec:
- the runner (68 µ$/s), hosting (139 µ$/min) and managed-node (139 µ$/min) rates;
- included runner time (3,600 / 100,000 / 5,000,000 s);
- Hobby's $0.50 AI allowance, which is a free allowance and not a charge (spec 004 decision 13);
- the ledger;
- top-up bounds, $5 to $10,000;
- the Enterprise trial, which pauses when it ends;
- unlimited members.

Nothing charges a percentage, a top-up fee or an AI markup.

---

## 2. Decisions

### 2.1 D18

D18 in spec 001 states the model: three kinds of time (machine time, builder time, bring your own), AI at cost, and no flat prices, percentages, markups or top-up fees. The numbers are in this spec and in spec 004.

### 2.2 Decisions

1. **Who is a builder.** A builder is a member whose effective permissions in the team include any token whose verb is not `read` (`roles::is_builder`). A role binding beyond reads makes a builder too ([spec 044](../044-access-control/spec.md)).
   - Base `viewer` is free. So is a custom role that only reads, which keeps R25 ("viewer = read-only") true.
   - Member, admin and owner are builders.
   - The server decides; the client never does.

2. **What "active" means: a heartbeat.**
   - Every 60 s (`setInterval`, the first tick 60 s after mount), the app posts one heartbeat if `document.visibilityState === "visible"` and the last `pointerdown`, `pointermove`, `keydown` or `scroll` was less than 300,000 ms ago. The comparison is strict, and `lastActive` starts at mount.
   - The call is fire-and-forget and never retried.
   - Listeners use `{ passive: true, capture: true }`: the shell scrolls inside a container, and `scroll` does not bubble.
   - Only browser sessions (`Principal::Account`) count. API keys (CLI device login, MCP OAuth, CI), assistant tool calls and system work never count.
   - **Membership is the only requirement.** No permission a custom role could leave out (such as `billing:read`) can switch builder billing off for the people given that role.
   - A client that blocks the heartbeat under-bills. That direction is safe and accepted. So is the other limit: any builder, or a stolen session, can script one heartbeat a minute.

3. **One minute, one team, once.**
   - Each heartbeat stores at most one row per (team, account, minute), with the minute taken from the database clock. Tabs, devices, retries and replicas all collapse into it.
   - The team billed is the session's active team, resolved by the server. The client sends the id of the team its tab shows. If that differs from the active team, nothing is recorded (`stale_team`).
   - A person active in two teams in the same minute, which needs two sessions, is billed once by each team.

4. **Builder rate per plan.**
   - `Plan.builder_hour_micro_usd` is Hobby 0, Pro 100,000 and Enterprise 100,000.
   - Operators may override it per plan in `billing.plans`. There are no per-team rates.
   - Hobby has `limits.builders = 1`. The limit is advisory: the page warns, and invites, members and roles are never blocked. The page counts builders, not all members.
   - Personal workspaces on Pro pay for builder time.

5. **How builder time is recorded.**
   - The roll-up turns closed minutes into one `builder_seconds` usage row per team per 5-minute wall-clock window, with quantity = 60 × builder-minutes.
   - The row is dated by the window's last minute. A window never crosses the account's `period_end`: minutes at or after it wait for the renewal.
   - Rows carry no per-person `detail`, because `/v1/billing/usage` is readable by every member.
   - The minute buckets keep per-person attribution. They are pruned 90 days after roll-up.

6. **When builder time is not billed.**
   - On a plan whose builder rate is 0: Hobby, or a lapsed subscription that falls back to Hobby (R126). Nothing is stored there at all.
   - While the standing is `PausedByCap` or `TrialPaused` (R34).
   - For a deleted team.
   - A staff hold does not stop builder metering, as it does not stop `ByoMeter`. A `trialing` team records like every other meter; what Stripe collects during a trial follows Stripe's trial rules.
   - Pause and plan are judged when a window rolls, not per minute, so at most one window per builder is billed or skipped across a pause boundary. A scheduled roll that runs before a team deletion's flush marks the last window `deleted`. Both limits can only under-bill, or stay within decision 12's overshoot.

7. **No flat plan price.**
   - Pro has `price_minor: Some(0)`. The field stays for the page; Enterprise is `None` (contact sales).
   - `settings()` refuses a plan with `price_minor > 0`: the Stripe plan Price is metered, so a flat display price would be a lie.
   - `STRIPE_PRICE_PRO` and `STRIPE_PRICE_ENTERPRISE` are metered Prices on `ever_builder_seconds`. Plan checkout sends no quantity, because Stripe rejects one on a metered line.

8. **What a cluster and a node are.**
   - **Cluster.** A connected cloud is one cluster: a `p_compute.clouds` row (workspace, provider), keyed `cloud:<provider>`. Reconnecting the same provider in the same period keeps the same key, so there is no second minimum.
   - **Node.** A node is a `p_compute.servers` row with `kind='cloud'` and that provider.
   - **Under management.**
     - A node is under management while its agent is online (`last_seen_at + 90 s`).
     - A cluster is under management while it is connected and its gate allows.
     - Cloud nodes left running after a disconnect keep counting under their cluster key.
   - **BYO Kubernetes.** Its key is `k8s:<cluster id>`.
   - **What never counts.** `runner-k8s` and hosting run on the installation's own cluster and are never billed as BYO.

9. **The control-plane charge.**
   - Per cluster and provider billing period, the charge in cents is `fee = max(round_half_up(node_minutes × 300 / 43,800), 1,000)`, that is `max(round(nodeHours × 300 / 730), 1000)` with node-hours = node-minutes / 60.
   - It is computed in billing and metered as cents (`control_plane_cents`), so the invoice line is exact.
   - It is accrued in deltas as time arrives. The deltas always sum to the fee of the period total.
   - The $10 minimum is accrued at the cluster's first presence in a period. It applies even at zero node-hours, because a managed cluster still uses control-plane capacity, and it is never prorated.
   - Accruals are keyed by the account's `period_end`. That value is stable across in-period plan splits (`apply_snapshot`), so a Pro→Enterprise change never charges a second minimum. When the same period's end moves without a close (a close that fell back to a calendar month and then got the provider's real date, or a trial extended in place), `apply_snapshot` moves the period's accruals and their settled observations to the new end in the same transaction (`store::rekey_period`).
   - **Dating.** Compute's node-minute events carry `since` and `until`, and billing dates them by `until` (`p_billing.node_minutes.since` holds the start; for presence it equals `at`). Time stamped at or after `period_end` waits until the renewal opens the next period.
   - **No minimum nobody owes.** An observation expires instead of settling when the account is not a live paid plan with `byo_clouds` (after a lapse to Hobby, for example, while the provider's webhooks lag). An observation whose span began before the period started never opens the period's accrual: it lands in an existing one, as after an in-period plan split, or expires. So a straggler from a closed period never charges a new $10 minimum.

10. **A `byo_clouds` gate.**
    - `GatedWork::ByoCloud`: the plan's `byo_clouds` feature, then standing.
    - It is asked when connecting a cloud, when creating a `cloud` server, and when metering cloud nodes or cluster presence.
    - `ByoMeter` covers BYO servers only.
    - A staff hold does not apply to `ByoCloud`, as with `ByoMeter`.

11. **How rates are represented.**
    - `Rate` is an untagged enum: `Whole(i64)` micro-USD per unit (every whole-number config parses) or `Ratio { micro_usd, per }`, computed exactly in i128.
    - The BYO server default is `Ratio { 3_000_000, 43_800 }`, exactly $3 per 730 h.
    - The AI rate must be `Whole(1)`.
    - Rounding is spec 004 decision 6's: each line and the period total round up to the cent ("a partial cent is a cent"). The Overview estimate can therefore be up to 1¢ per line above Stripe's invoice, never below it. The control-plane line is exact by construction.

12. **The spend cap needs no special code.** Both meters are in `Meter::ALL`, so `spend()`, `view()`, `position()`, the 75% alert, `PausedByCap` and `refusal()` cover them.
    - Ever One records the usage that crosses the cap and then pauses.
    - The overshoot is at most one builder window, one node delta or one $10 minimum (R34).

13. **Stripe names.**
    - Meter event names are `ever_builder_seconds` and `ever_control_plane_cents`. The `ever_` prefix keeps them apart from any other product's meters, so a shared Stripe account never counts an event twice.
    - Operators can remap them through `meter_events`, which is merged over the defaults. Metered Prices (`metered_prices`) merge over the default list in the same way, so leaving out the control plane's Price cannot leave its usage accepted by Stripe and never invoiced.
    - A meter with no mapping is refused, so its rows are set aside with `report_error` instead of being marked reported.

14. **Exactly once, before every close.**
    - `close_one`, `cancel`, `TeamDeleted` and a plan-change split in `apply_snapshot` first roll that team's builder minutes and settle its node time. The flushes repeat until nothing is left (`roll_fully`, `settle_fully`), and `close_one` flushes before each period it closes.
    - Only then do `report_all` and the close run, so every minute reaches the period and its final invoice.
    - `report_all` drains page after page. It fails, so the cancel or deletion is retried, when rows cannot be reported or the drain passes ten minutes.

15. **Ledger.** No new entry kinds are needed: credit draws are period totals. `close_period` stores the period's `lines` and the `rates` snapshot, so every draw can be explained later.

16. **Reconciliation with Stripe.** Usage totals per meter are not compared with Stripe's event summaries automatically; that would need new `PaymentsProvider` methods. Staff detail shows the counts of unreported and refused rows.

17. **Wording.** The copy says "metered per minute", the wording of the rates themselves. Usage is recorded in whole 60-second minutes.

18. **Bounds.** Top-up bounds stay at $5–$10,000. D18 covers charges, not bounds.

### 2.3 Settled choices

| # | Topic | Choice |
|---|---|---|
| Q1 | A connected cloud with zero nodes | It pays the $10 minimum (0 h → 1,000¢). The connect dialog warns. |
| Q2 | What "under management" means for a node | Its agent is online: the only time Ever actually manages it. |
| Q3 | Hobby's one builder | The page warns past it. Nothing is blocked. |
| Q4 | Read-only custom roles | Free: builders are classified by permission, not by role name. |
| Q5 | CLI, MCP and API-key activity | It never counts as builder time. An API key cannot tell interactive use from automation. |
| Q6 | How long per-person minute data is kept | 90 days after roll-up. It holds the team, the account and the minute, nothing else, and is used only for billing. It is needed to bill the contract, so it is not behind analytics consent. |
| Q7 | Per minute or per second | Per minute. |
| Q8 | The Enterprise builder rate | 10¢ per hour, which the operator can override per plan. |
| Q9 | Runner, hosting and node rates as exact ratios | They stay whole numbers per unit; D18 does not cover them. |
| Q10 | A markup on dedicated machines, a Pro trial | Neither exists. |

---

## 3. How it is built

### 3.1 Data

**`crates/plugins/billing/migrations`.**

```sql
-- Active builder minutes: one row per team, builder and database-clock minute (R30). The primary
-- key is the dedupe; usage_id names the usage row that billed the minute.
CREATE TABLE IF NOT EXISTS p_billing.builder_minutes (
    workspace_id TEXT        NOT NULL,
    account_id   TEXT        NOT NULL,
    minute       TIMESTAMPTZ NOT NULL,
    rolled_at    TIMESTAMPTZ,
    usage_id     TEXT,
    skipped      TEXT CHECK (skipped IN ('free_plan', 'paused', 'deleted')),
    PRIMARY KEY (workspace_id, account_id, minute),
    CHECK (usage_id IS NULL OR skipped IS NULL)
);
CREATE INDEX IF NOT EXISTS builder_minutes_to_roll
    ON p_billing.builder_minutes (minute) WHERE rolled_at IS NULL;

-- BYO node time and cluster presence from compute, deduplicated by event id (R123).
CREATE TABLE IF NOT EXISTS p_billing.node_minutes (
    id           TEXT        PRIMARY KEY,  -- compute-node:<server>:<until> | cluster:<ws>:<cluster>:<hour>
    workspace_id TEXT        NOT NULL,
    cluster      TEXT        NOT NULL,     -- cloud:<provider>; later k8s:<id>
    server_id    TEXT,
    minutes      BIGINT      NOT NULL CHECK (minutes >= 0),  -- 0 for a presence row
    at           TIMESTAMPTZ NOT NULL,
    state        TEXT        NOT NULL DEFAULT 'pending'
                 CHECK (state IN ('pending', 'settled', 'expired')),
    period_end   TIMESTAMPTZ,              -- the provider period it settled into
    recorded_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS node_minutes_pending
    ON p_billing.node_minutes (workspace_id, at) WHERE state = 'pending';

-- The control-plane charge accrued per cluster and provider period. Its usage rows always sum to
-- max(round(node-hours x 300 / 730), 1000) cents for the period.
CREATE TABLE IF NOT EXISTS p_billing.control_plane (
    workspace_id  TEXT        NOT NULL,
    cluster       TEXT        NOT NULL,
    period_end    TIMESTAMPTZ NOT NULL,    -- stable across in-period plan splits
    node_minutes  BIGINT      NOT NULL DEFAULT 0 CHECK (node_minutes >= 0),
    accrued_cents BIGINT      NOT NULL DEFAULT 0 CHECK (accrued_cents >= 0),
    first_seen    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, cluster, period_end)
);

-- What priced a closed period, so staff can explain every credit draw.
ALTER TABLE p_billing.periods ADD COLUMN IF NOT EXISTS lines JSONB;
ALTER TABLE p_billing.periods ADD COLUMN IF NOT EXISTS rates JSONB;

-- Node time is dated by the span it covers: `at` is its end, `since` its start (decision 9).
ALTER TABLE p_billing.node_minutes ADD COLUMN IF NOT EXISTS since TIMESTAMPTZ;
```

**`crates/plugins/compute/migrations`.**

```sql
-- Until when a connected cloud has been reported to billing as under management (spec 013).
ALTER TABLE p_compute.clouds ADD COLUMN IF NOT EXISTS managed_until TIMESTAMPTZ;
```

`p_billing.usage.meter` is TEXT with no CHECK, so new meters need no migration.

### 3.2 Contract: `crates/contracts/billing/src/lib.rs`

**`Meter`** has seven values. Two are derived by billing itself:
- `BuilderSeconds` (`"builder_seconds"`): active builder time in seconds, recorded by billing from the app heartbeat (R30);
- `ControlPlaneCents` (`"control_plane_cents"`): the BYO cloud and Kubernetes control-plane charge in cents, derived by billing from node time under management (R123).

There is no seat meter: `Meter::parse("seats")` is `None`.

**`GatedWork`.**
- `ByoCloud`: connecting a cloud, creating a server in it, or metering its nodes; the plan's `byo_clouds` feature, then standing (R120, R123).
- `ByoMeter`: metering a BYO server; needs a plan with BYO servers (R120).

**`UsageEvent` ids** include `builder:<ws>:<window>` and `control-plane:<ws>:<cluster>:<period_end>:<fee>`. `detail` may be a cluster key.

### 3.3 Tenancy

`crates/tenancy/src/roles.rs`:

```rust
/// A builder holds anything beyond read (D18, spec 013): viewers and read-only custom
/// roles are free.
pub fn is_builder(granted: &BTreeSet<String>) -> bool {
    granted.iter().any(|t| t.rsplit_once(':').is_some_and(|(_, verb)| verb != "read"))
}
```

`TenancyAuthorizer::builder_count(workspace)` counts the memberships whose base role's grants pass `is_builder` (member, admin, owner), plus those whose custom role's tokens pass it. It is for display only.

### 3.4 Catalogue and rates: `crates/plugins/billing/src/plans.rs`

**`Rate`.**

```rust
/// A price per unit in micro-USD: a whole number per unit (`68`) or an exact ratio
/// (`{"micro_usd": 3000000, "per": 43800}`). Whole-number configs parse as before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Rate { Whole(i64), Ratio { micro_usd: i64, per: i64 } }
impl Rate {
    /// ceil(units x micro_usd / per) in i128, saturating to i64; no f64 (constitution III).
    pub fn cost_micro(self, units: i64) -> i64 { /* … */ }
}
```

**`Rates`:**

| Field | Default |
|---|---|
| `runner_seconds` | `Whole(68)` |
| `hosting_minutes` | `Whole(139)` |
| `node_minutes` | `Whole(139)` |
| `byo_server_minutes` | `Ratio { 3_000_000, 43_800 }` |
| `ai_cost_micro_usd` | `Whole(1)` |

`Rates` has no builder or control-plane field. `Rates::of(meter) -> Rate` is an exhaustive match: `BuilderSeconds` returns `Whole(0)` (priced per plan, see `Plan::rate`), and `ControlPlaneCents` returns `Whole(10_000)`, fixed, because a cent is a cent.

**`Plan`.**
- `builder_hour_micro_usd: i64` (default 0).
- `rate(meter, rates) -> Rate` returns `Ratio { micro_usd: builder_hour_micro_usd, per: 3_600 }` for `BuilderSeconds`, and `rates.of(meter)` otherwise.
- `price_minor`: a flat monthly price in cents, 0 on every self-serve plan; `None` is contact sales.

**Default catalogue.**

| Plan | `price_minor` | `builder_hour_micro_usd` | Limits | Description |
|---|---|---|---|---|
| Hobby | `Some(0)` | 0 | `builders: 1` | "A generous free tier for personal projects. One builder, free. No card required." |
| Pro | `Some(0)` | 100_000 | — | "For teams shipping hosted Ever projects: unlimited builders, billed per active hour." |
| Enterprise | `None` | 100_000 | — | "Unlimited builders billed per active hour, custom usage, BYO Kubernetes, SSO and a dedicated support plan." |

**`spend()`** prices each line with `plan.rate(meter, rates).cost_micro(over)` and rounds with `micro_to_minor` per line and on the total.

### 3.5 The billing plugin: `crates/plugins/billing/src/lib.rs`

**Settings.**
- `control_plane: ControlPlanePrices`, with defaults `node_month_minor: 300`, `hours_per_month: 730`, `cluster_minimum_minor: 1_000`.
- `settings()` refuses:
  - any plan with `price_minor > 0` ("D18: plans carry no flat price; charge by time");
  - `rates.ai_cost_micro_usd != Whole(1)` ("R124: AI is passed through at cost");
  - a `Ratio` with `per <= 0` or `micro_usd < 0`, or a negative `Whole`;
  - a negative `builder_hour_micro_usd`;
  - `hours_per_month <= 0`, or a negative `node_month_minor` or `cluster_minimum_minor`;
  - unknown fields (`deny_unknown_fields`), so an invented `top_up_fee_percent` fails too.

  A deployment whose configuration sets a flat price or another AI rate therefore fails to start.

**`Gate::check`.** `ByoCloud` refuses with "Connected clouds need the Pro plan (this team is on {plan})" when the plan lacks `byo_clouds`; otherwise the standing refusal applies. The staff-hold block does not list `ByoCloud`.

**`Recorder::record`.**
- The insert lives in `store::record_tx(tx, account, catalogue, &UsageEvent) -> Result<bool, OneError>`: the deleted-team check, the `billable` rule (live, `at >= period_start`, paid plan) and `ON CONFLICT (id) DO NOTHING`. `record` calls `notice()` on a fresh row.
- `record` refuses `Meter::BuilderSeconds` and `Meter::ControlPlaneCents` with "this meter is derived by billing (spec 013)". No producer can inject them.

**Registrations.**
- The event consumer `ControlPlane` (§3.7).
- Jobs `billing.builder_time` every 60 s (`builders::roll`) and `billing.settle_control_plane` every 60 s (`control_plane::settle_all`).
- Route `POST /v1/billing/activity`.
- `compute.byo_minutes` feeds `byo_server_minutes`.

**Flushes** follow decision 14. A failure leaves the period open, so the close retries.

**`report_due`** loops over 500-row pages until the queue is empty or 50 s have passed. `report_all` drains without that budget (decision 14).

**`refusal()`**: "New metered work (runner, builder time, BYO servers and clouds) is paused …".

**`Overview`.**
- `plans` and `plan` are serialised through `PlanView { #[serde(flatten)] plan, paid: bool }`, where `paid` is `Plan::is_paid`. The page never infers paid from the price.
- `builders: { count, allowance }`: `count` from `tenancy.builder_count`; `allowance` is `plan.limits["builders"]`, or null for unlimited.
- `clusters: [{ cluster, node_minutes, fee_minor }]`: the current `period_end`'s `p_billing.control_plane` rows.
- `rates: { builder_hour_micro_usd, byo_server_month_minor: 300, node_month_minor: 300, hours_per_month: 730, cluster_minimum_minor: 1000 }`, derived from settings. The page prints these numbers and never hard-codes them.

### 3.6 Builder time: `crates/plugins/billing/src/builders.rs`

**`POST /v1/billing/activity`** with `{ workspace_id }`:
1. Any principal other than `Principal::Account` gets `204`, and nothing is written.
2. The server resolves the session's active team. If `workspace_id` differs, the answer is `{recorded:false, reason:"stale_team"}`.
3. If the person is not a builder there (decision 1), the answer is `{recorded:false, reason:"viewer"}`.
4. If the effective plan's builder rate is 0, the answer is `{recorded:false, reason:"free_plan"}`, and nothing is stored.
5. `INSERT INTO p_billing.builder_minutes (workspace_id, account_id, minute) VALUES ($1, $2, date_trunc('minute', now())) ON CONFLICT DO NOTHING`. A per-process throttle allows one insert per (session, team, minute); the primary key is the real dedupe.
6. The answer is `{recorded:true}`. Any storage error is logged and answered `{recorded:false}`; the endpoint never fails the app. CSRF applies, as to every cookie POST.

**`roll(deps, only)`**, the job `billing.builder_time`:
1. Lock unrolled buckets `FOR UPDATE SKIP LOCKED LIMIT 10_000`.
   - On a scheduled run, take minutes `< date_bin('5 minutes', now() - interval '1 minute', TIMESTAMPTZ '2000-01-01')`: closed windows only. Only teams with a minute before their period's end are picked, oldest first, so teams whose period end stayed in the past cannot crowd out the rest.
   - On a flush, take that team's minutes `<= date_trunc('minute', now())`.
2. Group the buckets by team and compute `view(ws)` once per team.
   - If the plan's builder rate is 0, mark the buckets `skipped='free_plan'`.
   - If the standing is `PausedByCap` or `TrialPaused`, mark them `skipped='paused'`.
   - If the team is deleted, mark them `skipped='deleted'`.
   - In each case set `rolled_at`; no usage is written.
3. Otherwise, buckets with `minute >= account.period_end` stay unrolled until the renewal. The rest are grouped by window: `date_bin('5 minutes', minute, …)`.
4. For each window, in one transaction:
   - lock `p_billing.accounts … FOR UPDATE`, which serialises concurrent rolls and flushes;
   - pick the id `builder:<ws>:<window_unix>`, or `builder:<ws>:<window_unix>:<k>` when k earlier rows exist for that window (only after a flush mid-window);
   - call `store::record_tx` with meter `BuilderSeconds`, quantity `60 × buckets`, `at` = the window's last minute, source `builder` and no `detail`;
   - set each bucket's `usage_id` and `rolled_at`.
5. After commit, call `notice(ws)` once per team.
6. Prune buckets rolled more than 90 days ago.

Volume: one usage row and one Stripe event per active team per 5 minutes, not per builder-minute.

### 3.7 The control plane: `crates/plugins/billing/src/control_plane.rs`

```rust
pub struct ControlPlanePrices { pub node_month_minor: i64, pub hours_per_month: i64,
                                pub cluster_minimum_minor: i64 }   // 300, 730, 1_000
/// The control-plane fee on node-minutes: max(round_half_up(m x 300 / 43_800), 1_000).
pub fn fee_cents(node_minutes: i64, p: &ControlPlanePrices) -> i64 {
    let per = p.hours_per_month * 60;
    let fee = (i128::from(node_minutes.max(0)) * i128::from(p.node_month_minor) + i128::from(per / 2))
        / i128::from(per);
    i64::try_from(fee).unwrap_or(i64::MAX).max(p.cluster_minimum_minor)
}
```

**The `ControlPlane` consumer** (`billing.control_plane`) takes `compute.byo_node_minutes` and `compute.cluster_managed`.
- It inserts the event into `p_billing.node_minutes` (`ON CONFLICT (id) DO NOTHING`). A presence event is stored with `minutes = 0`.
- An event without a `cluster` is refused as invalid.
- A fresh row is settled at once.

**Settling a team**, in one transaction:
1. Lock `p_billing.accounts … FOR UPDATE`, and read the pending observations ordered by `at`.
2. An observation with `at >= account.period_end` stays pending; it settles after the renewal snapshot.
3. Every other observation goes through `settle_one`:
   - It expires when the plan does not charge for clouds, or when its span began before the period started and the cluster has no accrual in this period (decision 9).
   - Otherwise it upserts and locks the `p_billing.control_plane` row for (`ws`, `cluster`, `account.period_end`), and computes `total = node_minutes + obs.minutes`, `target = fee_cents(total)` and `delta = target − accrued_cents`.
   - If `delta > 0`, it calls `store::record_tx` with id `control-plane:<ws>:<cluster>:<period_end_unix>:<target>`, meter `ControlPlaneCents`, quantity `delta`, `at = max(obs.at, account.period_start)`, source `compute` and detail `cluster`.
   - It updates the accrual row (`node_minutes = total`, `accrued_cents = target`) and marks the observation `settled` with its `period_end`.
   - The first presence or node-minute in a period accrues the 1,000¢ minimum at once.
4. Pending observations older than 2 days are marked `expired`. Nothing bills them; this happens only when a subscription ended with no renewal.
5. After commit, `notice(ws)`.

`settle_all`, the job, settles every team that has pending observations.

What this gives:
- The deltas sum to `fee_cents(period total)` in any order and any split of observations.
- No charge is written at close, so nothing races Stripe's invoice finalization.
- Fee already accrued stays through a pause or a disconnect.

### 3.8 Store and staff tools

- `store.rs` has `record_tx`, `rekey_period` and `clusters(conn, ws, period_end)`. `close_period` writes `periods.lines` (the `spend()` lines) and `periods.rates` (the rates snapshot, including `control_plane`).
- **Staff detail** (`staff.rs`) shows the period `{ start, end }`, `lines`, `spent_minor`, `builders { count, active_minutes }` (the period's bucket count, in aggregate only), `clusters`, and the counts of unreported and refused rows. `packages/plugins/admin/src/billing.tsx` renders them as a "This period" table. Remedies are credit grants; there is no other mutation.

### 3.9 Compute: `crates/plugins/compute/src/servers.rs`

**Metering** (every five minutes):
- The gate depends on the server's kind: `managed`, none; `byo`, `ByoMeter`; `cloud`, `ByoCloud`. Gate results are cached per (workspace, work) within a run.
- A `cloud` server emits `compute.byo_node_minutes` with `{ id: "compute-node:<server>:<until_unix>", workspace_id, server_id, size, cluster: "cloud:<provider or 'unknown'>", minutes, since, until }`. A `byo` server emits `compute.byo_minutes`; a managed one, weighted `compute.node_minutes`.
- The same job reports presence:
  1. `SELECT workspace_id, provider FROM p_compute.clouds WHERE managed_until IS NULL OR managed_until <= now() FOR UPDATE SKIP LOCKED`.
  2. For each row whose `ByoCloud` check passes, set `managed_until = date_trunc('hour', now()) + interval '1 hour'` and emit `compute.cluster_managed` `{ id: "cluster:<ws>:cloud:<provider>:<hour_unix>", workspace_id, cluster }`.
  3. A refused row is left untouched and tried again on the next run.
- The mapping from kind to event is a pure function, so it is unit-tested.

**Connecting a cloud** asks `ByoCloud` (and `TaskStart`). In the same transaction it sets `managed_until` and emits `compute.cluster_managed` for the current hour, so the minimum starts at connect.

**Creating a server** of kind `cloud` asks `ByoCloud`.

### 3.10 Stripe: `crates/plugins/payments-stripe/src/lib.rs`

- **`meter_events`** maps `builder_seconds → ever_builder_seconds` and `control_plane_cents → ever_control_plane_cents` by default; an operator's map is merged over the defaults.
- **`metered_prices`** defaults to `["STRIPE_PRICE_METER_CONTROL_PLANE"]`, and an operator's list is merged over it. `MANIFEST.env` lists `STRIPE_PRICE_METER_CONTROL_PLANE`, so the R14 guard holds; it is read through `env::operator_named`. A configured metered-price name with no value logs an error at `init` and is skipped.
- **Plan checkout** sends the plan's metered builder-time Price with no quantity. The forms are built by pure functions (`plan_checkout_form`, `top_up_form`), so both are unit-tested. A plan's `prices` entry names the env var that holds its metered builder-time Price.
- **`report_usage`** refuses a meter with no `meter_events` mapping (`no Stripe meter for …`), so billing sets the row aside with `report_error`.
- **One Price, one item.** The builder Price is the plan Price and must never also appear in `metered_prices`: two subscription items on one meter bill twice. `init` logs an error when a plan Price env name is also listed.

### 3.11 The web app

- **The heartbeat.** The billing plugin's web package has a root component, `BuilderHeartbeat` (`packages/plugins/billing/src/heartbeat.tsx`). The app mounts plugin roots, so a build without the billing plugin sends nothing, and self-hosting stays free (R5).
  - It beats only when `me()` is set, is not via an API key, has an active team, and `isBuilderUi(permissions)` holds. That check only saves requests; the server decides.
  - It posts `{ workspace_id }` to `/v1/billing/activity` under decision 2.
  - It stops its timer on 401, 403 or 404, and clears its listeners and timer in `onCleanup`.
- **`packages/plugins/billing/src/model.ts`.**
  - `Meter` includes `"builder_seconds" | "control_plane_cents"`. `Plan` carries `paid`, `builder_hour_micro_usd` and `limits`; `Overview` carries `builders`, `clusters` and `rates`.
  - `HEARTBEAT_MS = 60_000`, `IDLE_AFTER_MS = 300_000`, `ACTIVITY_EVENTS`, and `shouldBeat(visible, now, lastActive)`.
  - `isBuilderUi(perms) = perms.some(p => !p.endsWith(":read"))`.
  - `price(plan)`: `null` → "Contact sales"; `paid` with a builder rate above 0 → "$0.10 / active builder hour", formatted from `builder_hour_micro_usd`; otherwise "Free".
  - `planAction` decides from `paid`, `self_serve` and the catalogue order (`planRank`), never from `price_minor`.
  - `quantity()`: `builder_seconds` → a duration; `control_plane_cents` → money.
  - `builderNote(o)`, `allowanceLabel(n)`, and `clusterLabel("cloud:digitalocean") → "DigitalOcean"`.
- **The billing page** shows "Builders {count} / {allowance}", the over-allowance warning and the builder note in the plan section, and breaks clusters out in the meters section.
- **Compute.** The server kinds, the price note, the clouds page and the connect dialog state the fees. The numbers come from `/v1/billing`'s `rates`. Without billing (404, a self-hosted installation), no fee sentence is shown at all.

**Copy.**

| Where | String |
|---|---|
| Billing summary | "Billed by time only: machine time and active builder hours. No flat seat fees; members are unlimited and viewers are free." |
| Billing page intro | "The team's plan, the time its projects and builders use, and what that costs. Time-based, with no flat seat fees." |
| Usage section | "Runner time, builder time, hosting, servers and AI show up here as they are recorded." |
| Plans section | "A generous free tier plus paid tiers billed only by time — builder hours, machine time and BYO node-hours; AI at provider cost. Cancel anytime; your work stays in your own GitHub repos." |
| Plan card sub-line | "{Unlimited\|1} builders · viewers free" |
| `builderNote` | "Builders are billed $0.10 per active hour, metered per minute. Viewers are free." / "Builder time is free on this plan. Viewers are free on every plan." |
| Over-allowance | "Builders exceed your plan allowance. Upgrade to add builders." |
| `METER.builder_seconds` | "Builder time": "Active builder hours, metered per minute. Viewers are free." |
| `METER.control_plane_cents` | "Your clouds and clusters": "$3 per node per month, billed by the hour, with a $10 minimum per cluster each month." |
| `METER.byo_server_minutes` (hint) | "BYO servers under management, $3 per server per month." |
| Clusters breakdown | "DigitalOcean · 2,190 node-hours · $10.00 (min $10/cluster)" |
| Credit hint | "Top-ups are charged at face value, with no fee; tax is added at checkout." |
| Compute kind `byo` | "Any machine you run. Install the agent on it with one command. $3 per server per month while it's online." |
| Compute kind `cloud` | "Created in your connected cloud account, which bills you for the machine. Ever adds $3 per node per month, billed by the hour (minimum $10 per connected cloud each month)." |
| `priceNote(cloud)` | "`{price}` at `{cloud}`'s list price, billed to your `{cloud}` account; Ever adds $3/node/month, billed by the hour (min $10/cluster each month)." |
| Clouds page | "Connect your own cloud account to create servers in it. You pay your cloud directly; Ever adds only a time charge of $3 per node per month, billed by the hour, with a $10 minimum per connected cloud each month. No percentage fees. Its API token is stored sealed and never shown again." |
| Connect dialog | "Connecting {cloud} starts its $10 monthly minimum for as long as it stays connected." |
| `refusal()` | "New metered work (runner, builder time, BYO servers and clouds) is paused …" |

### 3.12 Stripe setup

| Object | Setting |
|---|---|
| Meter `ever_builder_seconds` | sum |
| Meter `ever_control_plane_cents` | sum |
| `STRIPE_PRICE_PRO`, `STRIPE_PRICE_ENTERPRISE` | metered on `ever_builder_seconds`, `unit_amount_decimal = 0.002777777778` (cents per second) |
| `STRIPE_PRICE_METER_CONTROL_PLANE` | metered on `ever_control_plane_cents`, 1¢ per unit |
| The BYO-server metered Price | `0.006849315069` cents per minute |

The decimals are rounded up at 12 places, so Stripe's line never lands exactly on a half cent.

---

## 4. Tests

### 4.1 Rust unit tests

| File | Test | What it pins |
|---|---|---|
| `crates/contracts/billing` | `meters_round_trip` | `ALL` has 7 meters and every name round-trips. `parse("seats")` is `None`: seats are billed only as active builder time, never by a seat meter. |
| `crates/plugins/billing/src/plans.rs` | `labs_numbers_and_builder_time` | `price_minor` Some(0) / Some(0) / None; builder rate 0 / 100,000 / 100,000; Hobby `limits.builders == 1`; included 3,600 / 100,000 / 5,000,000; features |
| | `builder_time_is_ten_cents_an_active_hour_with_no_cap` | On Pro: 3,600 s → 10¢; 5,400 → 15; 576,000 → 1,600; 3,600,000 → 10,000 |
| | `builder_time_is_free_on_hobby` | 1,000,000 s on Hobby → 0 |
| | `byo_servers_cost_three_dollars_a_730_hour_month` | 43,800 min → 300¢; 438,000 → 3,000 |
| | `rates_read_whole_numbers_and_ratios` | `68` and `{"micro_usd":3000000,"per":43800}` both parse; `{"rates":{"runner_seconds":100}}` parses |
| | `the_cap_counts_builder_time_and_the_control_plane` | `position()` alerts at 75% and pauses at the limit from builder seconds and control-plane cents alone |
| | `included_time_is_free_and_overage_rounds_up` | Included time and rounding |
| `crates/plugins/billing/src/control_plane.rs` | `the_control_plane_fee_matches_labs` | In node-minutes: 438,000 → 3,000; 131,400 → 1,000; 0 → 1,000; 219,000 → 1,500; 300,000 → 2,055; 730,020 → 5,000; 6,000 → 1,000 |
| | `the_minimum_applies_once_per_cluster_and_the_fee_never_falls` | Exactly 1,000 up to 146,072 node-minutes; monotonic; never multiplied by the node count |
| | `deltas_sum_to_the_period_fee_in_any_order` | A deterministic sweep over observation splits and orders |
| `crates/plugins/billing/src/builders.rs` | `windows_never_cross_a_period_end`, `a_second_batch_in_a_window_gets_its_own_id` | |
| `crates/plugins/billing/src/lib.rs` | `settings_refuse_markups_flat_prices_and_bad_rates` | AI `2` refused; `price_minor: 2000` refused; `top_up_fee_percent` refused; `per: 0` refused |
| | `published_rates_match_labs_320` | 10¢/h, 300¢ per server and per node month, 730 h, 1,000¢ minimum, 10,000¢ cap, 75% |
| | `producers_cannot_record_derived_meters` | `Recorder::record` refuses `BuilderSeconds` and `ControlPlaneCents` |
| | `settings_refuse_a_catalogue_without_hobby` | |
| `crates/tenancy/src/roles.rs` | `only_roles_that_grant_more_than_read_are_builders` | viewer false; member, admin and owner true; `{projects:read, billing:read}` false; `{console:attach}` true; empty set false |
| `crates/plugins/payments-stripe/src/lib.rs` | `every_billing_meter_has_a_default_stripe_event` | Loops `Meter::ALL` |
| | `an_unmapped_meter_is_refused_not_skipped` | |
| | `operator_meter_events_merge_over_the_defaults` | |
| | `a_plan_checkout_sends_no_quantity_for_its_metered_price` | |
| | `a_top_up_is_charged_at_face_value` | `unit_amount == amount`, one line, no fee metadata |
| `crates/plugins/compute/src/servers.rs` | `cloud_nodes_meter_node_minutes_with_their_cluster` | `byo` → `compute.byo_minutes`; `cloud` → `compute.byo_node_minutes` with `cloud:<provider>`; `managed` → weighted `compute.node_minutes` |

### 4.2 End-to-end tests (`crates/server/src/e2e.rs`, against the fake payment provider)

**`builder_time_is_billed_per_active_minute_for_builders_only`.**
- A Pro team has an owner, a member, a viewer and an API key.
- In one minute, the owner posts from two sessions and the member once.
- The viewer gets `reason:"viewer"`, the key gets 204, and a stale `workspace_id` gets `stale_team`.
- After winding the buckets back 10 minutes and running `billing.builder_time` twice: `builder_seconds == 120` in one `builder:` row, and `builders.count == 2`.

**`a_custom_role_without_billing_read_still_pays_builder_time`.** A custom role that can build but lacks `billing:read` is billed.

**`builder_time_is_free_on_hobby_and_stops_while_paused`.**
- A Hobby team gets `free_plan` and has no bucket rows.
- On Pro, with the cap set to $0.01 and one window rolled, the team is `paused_by_cap`.
- New buckets then roll as `skipped='paused'` with no usage row.

**`builder_time_counts_against_the_cap`.** With a $1 cap and 450 builder-minutes, the alert fires. At 600 builder-minutes the team is `paused_by_cap`.

**`connected_cloud_nodes_pay_by_the_node_hour_with_a_ten_dollar_minimum`.**
- A Pro team connects a cloud (fake verify) and gets a `kind='cloud'` server.
- Connecting accrues `control_plane_cents` 1,000, and `spent_minor` includes it.
- After winding `metered_until` back and running `compute.meter`: 146,000 node-minutes still total 1,000; 300,000 total 2,055 (a delta of 1,055); replaying the events changes nothing.
- A Hobby team's connect is refused by `ByoCloud`.

**`a_cluster_minimum_is_charged_once_per_billing_period`.**
- A plan change to Enterprise inside the period adds no second minimum.
- Disconnecting and reconnecting the same provider adds none.
- A presence event stamped after `period_end` stays pending and settles into the next period after the renewal snapshot, which accrues a new minimum.

**`stragglers_and_lapses_never_charge_a_cluster_minimum`.** Node time from a closed period, and node time after a lapse to Hobby, expire without opening an accrual.

**`a_period_end_that_moves_in_place_keeps_one_minimum`.** When the open period's end moves without a close, the accrual moves with it.

**`closing_a_period_flushes_builder_and_node_time`.**
- An immediate cancel rolls the open minutes and settles pending node time before `report_all`.
- The fake provider's usage holds both meters.
- `periods.lines` and `periods.rates` are written, and `credit_drawn == min(spent, credit)`.

**Other e2e tests that cover this spec.**
- `billing_runs_hobby_upgrade_cap_resume_top_up_and_cancel`: `plans[1].price_minor == 0`, `plans[1].paid`, `builder_hour_micro_usd == 100_000`, and a top-up raises `credit_minor` by exactly its amount.
- `byo_servers_connect_run_work_and_are_metered` (`kind='byo'`).
- `staff_grant_credit_and_hold_a_team`: the detail has `lines`, `builders` and `clusters`.

### 4.3 Web tests (`node --test`)

**`packages/plugins/billing/src/model.test.mjs`:**
- `price` gives "$0.10 / active builder hour", "Free" and "Contact sales".
- `planAction` treats Pro with `price_minor` 0 as a checkout, not a downgrade.
- `quantity` gives "1h 30m" for 5,400 builder seconds and "$10.00" for 1,000 control-plane cents.
- `builderNote`; `allowanceLabel`; the over-allowance flag leaves viewers out.
- "six idle minutes record four heartbeats"; "a hidden tab records nothing"; "a keydown resumes recording".
- "copy names no seat price, flat fee or percentage": it reads the billing sections and page and the compute model and clouds page, and bans `/per (builder )?seat/i`, `/never per seat/i`, `/\bno seat fees\b/i` (the copy says "no flat seat fees"), a `price()` result containing "/month", and any percentage other than 75%.

**`packages/plugins/compute/src/model.test.mjs`.** The kind descriptions and `priceNote` match `/\$3/`, `/by the hour/` and `/\$10/` when rates are given, and show no fee sentence without them.

**`apps/app/src/pages.a11y.test.tsx`.** Its billing fixture carries `price_minor: 0`, `paid`, `builder_hour_micro_usd: 100000`, `limits`, `builders`, `clusters` and `rates`.

### 4.4 Stripe test mode

A run against Stripe's test mode checks that:
- a Pro checkout on the metered builder Price succeeds with no quantity;
- `ever_builder_seconds` and `ever_control_plane_cents` events are accepted;
- the invoice's control-plane line equals `fee_cents` exactly, and the builder line is within 1¢ of the Overview;
- a cancel's final invoice includes the flushed builder and node time.
