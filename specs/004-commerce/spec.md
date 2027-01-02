# Spec 004: Commerce

**Parent:**
- [spec 001](../001-platform/spec.md): decisions D1, D6, D13, D18 (detailed in [spec 013](../013-d18-time-billing/spec.md)); FR-009, FR-010, FR-011, FR-017; user story US7.
- [rules.md](../001-platform/rules.md): R4, R5, R25, R30–R37, R44, R68, R76, R81, R110, R120–R127, R140, R144, R152.

## 1. Scope

| Crate | Tier | What it does |
|---|---|---|
| `core::money` | T0 | `Money { minor: i64, currency }`, shared with Ever Now (D1). Checked arithmetic, `rust_decimal` rates, no `f64`. |
| `crates/ledger` | T2 | The double-entry ledger, shared with Ever Now: append-only, balanced at commit, idempotent per `(kind, reference)`, hash-chained. It is the record for prepaid credit under every payment provider (R125, decision 14). |
| `contracts/payments` | T1 | `PaymentsProvider`: customer, subscription (plan, cancel, portal), top-up checkout, usage reporting, credit balance, a subscription snapshot (R36: converge by re-reading), webhook verification. Registry `PaymentsProviders`. |
| `contracts/billing` | T1 | `Meter`, `UsageEvent { id, workspace, meter, quantity, at, source }`. The `Metering` slot records usage; the `BillingGates` slot holds `check(workspace, GatedWork)`. `Standing`: active, past_due, canceled, paused_by_cap, trial_paused. |
| `billing` | plugin | Plan catalogue (config), accounts and periods, usage (deduplicated by id, R33), entitlements derived and never stored (R32), the spend cap (75 % alert, pause above the cap, raise to resume, R34), the account state machine, and the wallet (top-ups at face value, R125). Fills `BillingGates` and `DeployGates`. Serves `/billing`. |
| `payments-stripe` | plugin | Stripe test and live mode. The webhook is verified (`t=`/`v1=`, 300 s tolerance, several `v1` values during rotation), deduplicated, and converged by re-reading. Routes `/v1/hooks/payments/stripe` (any provider at `/v1/hooks/payments/{provider}`) and the alias `/api/webhooks/stripe` (R140). |
| `payments-fake` | plugin | For tests and self-hosting: a deterministic subscription state. |
| `webhooks`, `webhooks-svix` | plugin | Signed outgoing webhooks (D6), with Svix as an optional sender behind a sender slot. |
| `compute` (extended) and `cloud-digitalocean` | plugin | Managed and BYO servers, connected clouds, cluster nodes, observed-minutes metering (FR-010); connected-cloud node minutes billed as the control-plane charge. Attached clusters are [spec 028](../028-kubernetes-targets/spec.md). |

**Changes to the producers of usage:**
- tasks report their duration and runner in `task.finished`;
- console emits `console.session_ended` with its duration and runner;
- hosting emits serving intervals per environment;
- the assistant emits `assistant.usage` (cost in micro-USD);
- compute emits `compute.byo_node_minutes` (connected-cloud node time, with its cluster) and `compute.cluster_managed` (a connected cloud's presence, hourly), which billing settles into the control-plane charge (spec 013);
- billing rolls up builder time itself from the app's heartbeat (`POST /v1/billing/activity`; spec 013).

Console, tasks, the assistant and BYO metering consult `BillingGates` before starting metered work (R68, R127).

## 2. Decisions

1. **Time only (D18, detailed in spec 013).**
   - No flat seat fees, no flat plan prices and no markups: seats are billed as active builder time.
   - Meters:
     - `runner_seconds`: consoles, builds, tasks;
     - `hosting_minutes` per environment;
     - `node_minutes`: Ever-hosted nodes, per size, from the catalogue;
     - `byo_server_minutes`;
     - `ai_cost_micro_usd`: at cost, never marked up; zero under BYOK;
     - `builder_seconds`: active builder time, rolled up by billing from the app heartbeat (decision 17);
     - `control_plane_cents`: the BYO cloud/Kubernetes control-plane charge, derived by billing from node time under management (decision 18).
   - **Plans:**

     | Plan | Price | Builders | Included runner time | Notes |
     |---|---|---|---|---|
     | Hobby | $0 | 1 builder, free | 3,600 s | Default for new workspaces; no card (R31). |
     | Pro | no flat price | $0.10 / active hour | 100,000 s | Unlocks BYO servers and clouds (R120). |
     | Enterprise | contact sales | $0.10 / active hour | 5,000,000 s | Unlocks BYO Kubernetes and SSO (R120). |

     Included minutes don't roll over; the wallet never expires (R122).
2. **`billing:manage` is held by owner and admin** (R25). `billing:read` is held by every member.
3. **Pause rules.**
   - A cap pause blocks new metered work only: console and task starts, AI calls, BYO metering, builder-time and BYO cloud metering.
   - Promote and rollback consult the gate (R76), and the gate allows them, because a re-point runs no compute and sites keep serving (R152).
   - `past_due` keeps full access (R35). `canceled` falls back to Hobby limits (R126).
   - No path ever touches the user's Git or published sites (R4).
4. **The payment provider is the record of the subscription and the invoice.** Prepaid credit is in the ledger (decision 14).
   - Usage goes to Stripe meter events, with an `identifier` equal to the usage row's id.
   - Subscriptions converge by re-reading the subscription on every relevant event (R36).
   - A provider outage shows a safe Hobby view and never blocks work in progress.
5. **Usage is recorded once, at the source's end.** A finished task, an ended console session, or an hour of serving each produce one usage event, deduplicated by id. Only **accepted** re-renders count as metered builds (R33).

6. **Rates beyond the included time** (micro-USD per unit, configurable as `billing.rates`):

   | Meter | Rate | Per | What it comes to |
   |---|---|---|---|
   | `runner_seconds` | 68 | 1 | about $0.245 an hour |
   | `hosting_minutes` | 139 | 1 | $6 per environment-month |
   | `node_minutes` | 139 | 1 | the default size; the node catalogue prices sizes |
   | `byo_server_minutes` | 3,000,000 | 43,800 | exactly $3 per server per 730-hour month (R123) |
   | `ai_cost_micro_usd` | 1 | 1 | at cost (R124); billing refuses any other rate |
   | `builder_seconds` | per plan: 100,000 | 3,600 | $0.10 per active builder hour on Pro and Enterprise, 0 on Hobby (decision 17) |
   | `control_plane_cents` | 10,000 | 1 | a cent is a cent (decision 18) |

   A rate is a whole number per unit or an exact ratio (`{"micro_usd": …, "per": …}`), computed in integers. Spend rounds **up** to the cent, because the cap protects the customer. The estimate rounds up per line, so the invoice can be up to 1¢ per line lower; the control-plane line is exact.
7. **Hosting allowance.** Hobby includes one always-on environment (44,640 minutes, a 31-day month); Pro includes ten; Enterprise includes a hundred. Without an allowance, every Hobby site would pause the team's new work on its first day.
8. **The limit.**
   - On a paid plan, the limit is the cap plus prepaid credit.
   - On Hobby, or after a cancellation, the limit is the credit alone.
   - So running out of Hobby's included time pauses new metered work until the team upgrades or tops up. That is the "Hobby limit" (R126), and it uses the same `paused_by_cap` standing with its own message.
9. **Credits are part of `billing`**, not a separate plugin. The wallet is the `wallet:<workspace>` liability account in the ledger. Credit is drawn when a period closes, at most the period's spend.
10. **Metering is event-driven.**
    - Producers publish durable outbox events with their measure:
      - `task.finished` (`seconds`, `runner`);
      - `console.session_ended` (`seconds`);
      - `assistant.usage` (`cost_micro_usd`);
      - `hosting.serving` (`minutes`, published every five minutes per served environment, whole minutes only);
      - `compute.byo_minutes`, `compute.node_minutes`, `compute.byo_node_minutes` (with its `cluster`) and `compute.cluster_managed` (spec 013).
    - Billing's `billing.usage` consumer records them.
    - A failed write is retried and never dropped (R33). The `Metering` slot stays available for producers that measure in-process.
    - Producers check `BillingGates` before they start metered work:
      - a task start;
      - a console open (an attach while paused is read-only);
      - an assistant model call.
11. **Periods.**
    - Hobby periods are calendar months (UTC).
    - Paid periods follow the provider.
    - A plan change, a lapse or a renewal closes the old period first. The period is recorded in `p_billing.periods` and its credit is drawn, so usage is never billed twice or lost.
12. **Fake provider.**
    - `payments-fake` is opt-in (`{"enabled": true}` or `ONE_PAYMENTS_FAKE=1`).
    - Its hosted checkout is a page that completes on Pay. It then publishes a `payments.hint` event, which billing handles exactly like a verified webhook.

13. **AI on Hobby.**
    - Hobby includes $0.50 of model cost a month, charged at cost. It is a free allowance, not a charge.
    - Beyond that allowance, model calls need prepaid credit, and the gate refuses them without it.
    - AI overage beyond the credit never pauses a Hobby team's other work. The most it can cost the platform is the one call that crosses the allowance.
14. **The ledger is always the record of prepaid credit**, whatever the provider (R125).
    - A top-up is posted to the ledger once per checkout session.
    - When a period closes, credit is drawn against that period's spend.
    - On a paid plan, the draw becomes invoice credit at the provider: a Stripe customer-balance credit, idempotent per period.
    - Hobby credit therefore can never be spent twice.
15. **Billable usage.** A usage row is billable when it was recorded on a live paid plan.
    - Only billable rows are reported, so Hobby usage never reaches the provider after an upgrade.
    - A row the provider refuses is set aside with its reason, and the rest keep reporting.
    - Usage is reported before an immediate cancellation, which sends the final invoice.
16. **Servers.**
    - A team can have at most 10 servers.
    - Managed servers need a paid plan.
    - Servers the platform creates enrol with a single-use token that lasts one day. Their containers are cut off from the cloud metadata address.
    - A pause stops BYO metering, builder time and BYO cloud metering (R34). Managed servers keep running and metering, because they are infrastructure the team asked for; the team can delete them.
    - Connected-cloud servers are billed as cluster nodes (the control-plane charge, decision 18); `kind='byo'` stays a per-server charge.
    - A deleted team's servers are deleted, and its subscription is cancelled with a final invoice (R37).
17. **Builder time** ([spec 013](../013-d18-time-billing/spec.md) decisions 1–6).
    - A builder is a member whose role grants more than read; viewers and read-only custom roles are free.
    - The app posts a heartbeat once a minute while a builder's tab is visible and they interacted in the last five minutes. Only browser sessions count; API keys, the assistant and system work never do.
    - One row per team, builder and database-clock minute; billing rolls closed five-minute windows into `builder_seconds` usage, never across a period's end, and flushes before every close, cancel or team deletion.
    - Nothing is billed on a plan whose builder rate is 0 (Hobby), while paused, or for a deleted team.
18. **The control plane** ([spec 013](../013-d18-time-billing/spec.md) decisions 8–10).
    - A connected cloud is one cluster (`cloud:<provider>`); its nodes are its `kind='cloud'` servers, under management while their agent is online.
    - Per cluster and provider period, the charge is `max(round(node-hours × 300 / 730), 1000)` cents, accrued in deltas as time arrives; the $10 minimum accrues at the cluster's first presence in a period.
    - A `byo_clouds` gate (`GatedWork::ByoCloud`) guards connecting a cloud, creating a server in it and metering it.
19. **No plan limits where nothing is sold** (constitution XIII, R5).
    - Plan limits apply when a payment provider is registered, when `billing.provider` names one, or when the operator wrote `billing.plans`, `billing.rates` or `billing.control_plane`.
    - Otherwise the free plan is unlimited: every feature is open, no usage is charged and nothing pauses. Usage is still measured. The plan keeps its key, `hobby`.
    - A named provider whose key is missing keeps the limits, so an installation that sells does not lose them by a missing variable. The server warns about it at boot.
    - A team whose subscription is still live keeps that plan's terms.

## 3. Acceptance

The whole flow runs against `payments-fake` in CI, and against Stripe test mode in the live tier (R144), in order:
1. Hobby;
2. metered minutes;
3. upgrade;
4. the spend cap is reached and the workspace pauses;
5. the cap is raised and the workspace resumes;
6. cancel.

Throughout, work and sites stay intact.

Also:
- A webhook delivery verifies with a stock Standard Webhooks library, and the signing matches the specification's reference vector.
- BYO: connect a server, assign it to a project, and meter it.
- Spec 013's e2e tests: `builder_time_is_billed_per_active_minute_for_builders_only`, `builder_time_is_free_on_hobby_and_stops_while_paused`, `builder_time_counts_against_the_cap`, `connected_cloud_nodes_pay_by_the_node_hour_with_a_ten_dollar_minimum`, `a_cluster_minimum_is_charged_once_per_billing_period` and `closing_a_period_flushes_builder_and_node_time`.
