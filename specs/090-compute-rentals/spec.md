# 090 · Standalone compute rentals

**First increment: opt-in simulation.** A workspace can estimate and rehearse a VM lease, a single CI job or a disk snapshot without creating an application. People and delegated clients share one action registry. Hosted capacity and payment execution are separate, unreleased capabilities.

## Boundaries

| Existing spec | Relationship |
|---|---|
| 013, 045 | Leave all plan and payment meters untouched. New rental estimates use integer nano-USD, durations in seconds and a separate simulated budget. |
| 048, 080, 081 | Listing a customer's cloud, adopting a server and buying Ever capacity are independent actions. New account plugins declare their actual kinds and scopes. A guest remains provider-billed after enrollment or disconnect. |
| 052, 053, 079 | Stop releases simulated CPU. A stopped root has a limited recovery window. Restart uses a fresh generation. Restore creates a new VM from an independently retained disk version. This has no effect on existing dedicated capacity semantics. |
| 054 | CI time is elapsed execution, measured in seconds. A CI guest never produces a second VM charge. |
| 073 | Registry permissions and confirmation hints apply to every surface. No existing role, key or agent can spend money through this simulator. |

## Simulator contract

An installation setting `compute.rental_simulation` defaults to false. Only the catalog is available then. The [user guide](../../docs/platform/rentals.md) specifies supported inputs, actions and limits. Use a single test region and image with no driver, credentials, SSH or payment calls.

The database serializes changes on a bounded workspace journal. Read and quote require `compute:read`. Simulated changes require `compute:manage`. Each estimate binds an actor, action, original intent, source generation, effective test rate, expiry and maximum. Only a matching credential can accept that quote once. Reject changes to a request key's meaning. Preserve the first response across retries, even after expiry. Audit state transitions in the same transaction. The database clock defines elapsed time and expiry independently of worker availability.

VM and runner time rounds a final fractional second up once per interval. Stop and cancellation release unused exposure. Completed usage stays in the simulation's cumulative budget. A snapshot quotes an upper size and settles against logical disk size. Bound stored history and key length. Do not copy simulator records into real orders or financial statements.

### Test credit

The simulation journal serializes writers in each workspace. The same transaction holds the full quote in `p_compute.rental_reservations`, consumes the quote and writes the receipt, jobs, events and audit. One operation and one quote can each identify only one reservation in a workspace. A retry returns the saved receipt. A restart needs a new quote and operation.

| Phase | Committed test credit | Next phase |
| --- | --- | --- |
| `reserved` | Full ceiling, including any storage allowance | Delivered, cancelled or failed |
| `delivered` | Requested seconds times the confirmed per-second rate | Settled |
| `settled` | Final billed seconds times that same rate | Terminal |
| `cancelled`, `failed` | Zero, no delivery | Terminal |

Once delivered, a runner cancellation settles the elapsed interval. Only cancellation before delivery releases the full amount without a meter. Committed credit includes accrued usage. Never add accrued usage to that amount again. The database derives the amount from the phase, duration and immutable rate. The journal supplies elapsed time, including the final partial second. Expiry is visible before a deadline job posts settlement.

Before each new admission or assignment, compare every stored reservation with its journal generation under the workspace lock. A disagreement blocks new work even if totals still match. Only a matching transition can update a row. Older intervals without quote IDs keep their original journal accounting and still consume credit. No copied payment records or synthetic invoice lines. Upgrade API and worker processes together before enabling simulation. Older workers cannot advance these reservations.

### Queued placement

`compute.rental_queued_delivery` defaults to false. With simulation enabled, the catalog and new quotes advertise the optional 120-second window. Bind the mode to the quote, including approvals. Keep the original receipt on retry. Older journals imply immediate delivery. Use the same configuration for API and workers.

| Transition | Transaction under the workspace lock |
| --- | --- |
| Accept create, restart, CI job, capture or restore | Reserve the entire quote and a concurrency slot. Store the actor IDs in the journal. Enqueue `compute.place_simulation` now and at the cutoff. Expose `queuedAt` and `placementDeadline`. Omit runtime timestamps. |
| Attempt placement | Preflight the actor's current role and session or key outside the lock. Match the reserved actor under lock, repeat the strict key scope check and check current policy, source generation and database time. One `p_compute.rental_placements` row per workspace and operation fixes the resource and start time. Enqueue `compute.confirm_simulation` with that write. |
| Confirm or recover a receipt | Match both IDs and require `queuedAt <= startedAt < placementDeadline`. Open the interval once using the recorded start, even after expiry. Release any excess snapshot ceiling. The cutoff job can complete a lost confirmation. |
| No placement | On denial, stale input or timeout mark the pending operation `failed`. Before placement, a VM stop or runner cancellation marks it `cancelled`. Set `endedAt`, release all exposure and omit usage events. Retain the prior VM after a failed restart. |
| Concurrent stop | Read the placement receipt before cancelling. If present, confirm it and apply the ordinary stop under one lock. A replay cannot reassign the operation. |

Worker payloads carry only workspace and operation IDs. A queued record past its cutoff retains the hold until a worker determines the outcome. Current status comes from resource reads and usage. Never infer failure solely from a late acknowledgement. Keep the simulator enabled while draining reservations, even if switching back to immediate delivery.

### Interval events

The transaction that confirms delivery adds one `compute.simulation_opened` message to the workspace compute topic, marks the operation pending in its journal and schedules one `compute.finish_simulation` job at the deadline. Immediate delivery does this during acceptance. Explicit stop and cancellation of a delivered resource publish `compute.simulation_closed` and clear the pending marker immediately in the same transaction. On natural expiry the worker does this under the same workspace lock. A lost worker acknowledgement, replayed commitment or late job cannot append a duplicate close. A restart gets a distinct operation ID. Older intervals with no marker stay silent.

The event time is the effective start or end. Consumers should deduplicate delivery by event ID, group by operation ID and use the latest amounts for that interval. Never sum two cumulative values for the same operation. Omit caller, input, quote, request key and repository details. The worker may lag while disabled or offline. It cannot change the approved duration, reach a host, charge a card or create a ledger entry.

## Acceptance

With `compute.rental_agent_approval` enabled, automated orders require an explicit decision
on the original quote. Keep approval state and requester binding on that quote under the
workspace journal lock. Accept review only from a signed-in manager. Exclude review tools
from MCP discovery and refuse direct MCP invocation even with browser cookies. When review
is mandatory, only key-authenticated MCP clients may order. An approved order can still be
rejected before use. A rejected or expired quote cannot be approved. The server audits
each transition and rechecks caller, intent, scope, source, balance and expiry on acceptance.
The option defaults to false. It never lets an automated client accept legal terms or
delegate spending. Manager session identity is sufficient for simulated review. A real
service will require separate verified approval and delegated limits.

### Optional agent limits

`compute.rental_agent_limits` is absent by default. When present it implies review.
The configured policy applies independently to each (workspace, account). Only live,
explicitly scoped personal API keys can request review or commit for an automated
caller. Require the workspace role and key to each grant both `compute:spend` and
`compute:manage`. A browser session needs both permissions to decide or place an
order. A stop or cancel still requires only management. Quotes and usage require read.

Expose `permission`, `additional_permissions` and `explicit_key_scopes` in the
action descriptor when applicable. Discover and invoke against the same principal
and workspace policy. Never combine unrelated project grants. Validate scope again
after waiting for the journal lock. Keep the primary token alone on legacy actions.

Bind the policy values to automated quotes and show them on review. Reject requests,
approvals or new commitments under different limits. Allow a stale rejection.
Before accepting, check exact approved maximum, duration, per-order cap, concurrency
and remaining budget under the journal lock. Sum accrued usage plus holds on all
the member's key intervals, including retired keys and earlier generations. Use the
same clock and attribution for `usage.agentBudget`. Exclude human activity and other
members from this subtotal. Keep the independent team limit and idempotent receipts.

### Acceptance checks

- Race two personal keys with separate approved VM quotes that only fit individually. Expect one admission, one conflict, one interval and a stable replay across surfaces. A manage-only key can close the admitted interval.
- Reject empty, partial, retired or paused key authority. A policy change invalidates pending acceptance. Show the manager all limits and the requester before confirmation. Do not send key identifiers to the browser.
- Verify the caller's subtotal against a 61-second early stop. Check that expiry releases concurrency, accrued usage persists across key rotation, and malformed limits prevent startup.

- With the simulator off, offers are empty and lifecycle tools are absent.
- With automated review on, exercise request, status, rejection, approval, revocation and expiry. Prove an agent cannot decide via either a key or a cookie-authenticated MCP call. Confirm only the original credential can consume an approved quote. A repeated request or decision cannot extend the quote or reverse rejection.
- List, quote and inspect as a reader. Reject commits even with a valid quote. Fail closed on foreign credentials and resources.
- Exercise all registered operations over the same schemas. Confirm a VM twice concurrently through different interfaces with identical credentials and request key. Observe a single allocation and audit entry.
- Simulate one second of each resource. Stop a ten-minute VM at 61 seconds. Retain the exact charge, release the remainder, and reject overspend under concurrent reservations.
- Verify restart and restore source generation checks, expired quotes, job deduplication, capture limits, retention and nondestructive restore.
- A connected account never becomes a rental. Read-only plugins cannot perform changes at their providers.
- [Connected snapshot discovery](../../docs/platform/connected-accounts.md#snapshots-in-connected-accounts)
  uses `cloud.snapshot` and the workspace discovery permission. The API, CLI and MCP list the
  same inventory. Discovery keys cannot authorize a rental restore. Provider storage sizes and
  disk requirements stay outside the rental usage ledger.
- Reload a snapshot after a price or capacity change. Its original disk basis and rate survive. Split accrued usage into UTC months by subtracting cumulative quantities at each boundary. Carry fractions of a cent across months. A running interval spanning a year boundary must reconcile exactly with the total and the sum of its product amounts.

## Delivery recovery tests

Use the simulator's accepted operation and quote as the input to a test-only host.
Give the host its own clock, generation fence and persistent test disk. Reload host
and controller state independently. Replaying a lost reply must find the same
assignment and original delivery time. An unknown outcome blocks a second writer.
Reject a changed assignment or workspace, stale access and a late delivery after
cancellation. Expiry must work without the controller.

Feed confirmed delivery intervals into the same usage calculation as the API.
Exclude queue time. In the 600-second c4 case, deliver after 30 seconds, stop
after 61 more and verify 183,000 nano-USD accrued and 1,617,000 released.
Restart the same disk under a fresh operation and verify its marker. Restore a
point-in-time copy to a distinct disk. A new job attempt gets no previous job data.
Keep the independent host and disk exercise in the test build. Both HTTP delivery
modes store only metadata. The queued simulator shares one database with its
receipt table, so it cannot establish recovery across a real host outage.

## Gates for real service

The simulator is deliberately incapable of becoming a real driver by setting a flag. Real allocation requires separate, explicitly enabled infrastructure, reviewed SKUs, a dedicated isolated host pool, independent time and spending enforcement, resource-scoped grants, accepted effective terms, auditable billing holds and reconciled usage. Require a verified access path, recovery and off-host restore drill, tenant separation, disposal receipts and an abuse response process. CI needs an authorized repository installation and a fresh isolated worker per job. Provider operations require a verified account, documented capability and separate authorization. Until these gates pass, do not advertise capacity or collect rental payments.
