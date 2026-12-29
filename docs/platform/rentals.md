---
title: "Compute rental simulator"
description: "Try a VM, a CI runner, and a disk snapshot with simulated usage and no charges."
sidebar_position: 10
---

Try a VM lifecycle, estimate CI runtime or practice a snapshot restore from **Infrastructure → Rentals**. You only need a workspace. The simulator never contacts a host, copies a disk, runs a job or charges a payment method. Its example rates are test data. Simulations stay separate from [your actual servers](/platform/compute) and [connected accounts](/platform/connected-accounts).

## Enable the simulator

An operator can add `"compute": {"rental_simulation": true}` to the installation's existing `ONE_PLUGIN_CONFIG` object and restart the API. Preserve any other compute settings. The default is off. Check `GET /v1/compute/rentals/catalog` to see whether it is enabled. When disabled, the catalog has no offers and the simulator's other actions are unavailable.

Use synthetic repository names and job references. Simulation records are saved in the team database and visible to team members with `compute:read`. This permission allows estimates and status checks. Simulated changes require `compute:manage`. Real paid ordering is unavailable even to administrators.

## Try a VM

1. Open **Rentals**, choose **Machines**, then **New VM**. Select a size and enter a time limit in seconds.
2. Review the simulated maximum and the per-second and hourly rates. A quote lasts five minutes. It does not reserve anything.
3. Confirm to create a simulated VM. Check its ID and accrued usage. Stop it to release the remaining simulated charge. You can start the same ID again at its original size for up to 72 hours after stopping.
4. To keep a separate simulated disk version, select the VM and request a snapshot. Specify a storage ceiling large enough for the entire source disk. Restore a ready snapshot to create a separate VM with a disk at least as large as the original disk.

There is no shell or file content in the simulator. By default the VM starts immediately. Once it starts, the clock keeps running while you are away. Reload the list to check a deadline. An expired simulation remains visible in the history.

## Try queued delivery

To rehearse a delay between accepting an order and delivering it, add `"rental_queued_delivery": true` alongside `"rental_simulation": true` in the compute settings. Restart the API and workers with the same configuration. Run the workers throughout the exercise. The catalog and each new quote show `queuedDelivery: true` and `placementWindowSeconds: 120`. Request a fresh quote if the operator changes the delivery mode.

1. Save the original order's `id`, `operationId` and request key. A `queued` receipt reserves the full maximum. The queue counts toward the concurrency limit. Waiting accrues zero usage.
2. Check **Usage** for the operation or call the corresponding `get` command or MCP tool. Match the operation ID as well as the resource ID. Retrying the original order returns its initial receipt. It cannot tell you whether delivery has finished.
3. Wait for a `ready` VM or snapshot, or a `running` runner, before using it. A short job can already be complete by the next check. The usage clock starts at `startedAt`. For example, waiting 30 seconds for a c4 VM and then running it for 61 seconds accrues 183,000 nano-USD.

The worker must record delivery before `placementDeadline`, 120 seconds after `queuedAt`. If it misses that window or the request loses authorization before placement, the operation fails and releases the hold. A worker outage can delay reporting and release. A queued row past its deadline may still have a delivery receipt awaiting confirmation. Keep checking the same operation and avoid ordering a replacement.

You can stop a queued VM or cancel a queued runner. Before placement, cancellation releases the full hold. After placement, it settles the elapsed seconds. A failed or cancelled restart leaves the previous stopped VM in **Machines**. Check **Usage** for the restart attempt. A queued snapshot has no cancel action.

Teams with `compute:read` can follow `compute.simulation_opened` and `compute.simulation_closed` on their compute topic. Match each interval by `operationId`. A restart keeps the VM ID and starts a new interval. The amounts in these events are cumulative for that interval. A stop or cancellation closes it immediately. On expiry the worker may report the close later. Use the event's `at` time and check the usage report for current totals. Delivery delays never add billable seconds.

## Use the CLI

Set `ONE_URL` to your installation's API address and supply the workspace key through `ONE_API_KEY` in your secure environment. These examples use shell variables for IDs returned by earlier commands. Use a new request key for each distinct change.

```sh
ever-one rentals catalog --json
ever-one rentals quote --kind vm --size c4 --seconds 600 --json
```

Read the quote. Set `QUOTE_ID` to its `quoteId` and `LIMIT` to the maximum you approve in nano-USD, an integer string. One dollar is one billion nano-USD. The server rejects a limit below the quote. Run the following commands one at a time. Set `VM_ID` from the create response's `id`. For each subsequent quote, use the same two fields for the corresponding pair of variables, such as `START_QUOTE` and `START_LIMIT` or `RESTORE_QUOTE` and `RESTORE_LIMIT`.

```sh
ever-one rentals create --quote-id "$QUOTE_ID" --max-nano-usd "$LIMIT" --request-key demo-vm-01 --yes --json
ever-one rentals list --json
ever-one rentals get "$VM_ID" --json
ever-one rentals usage --json
ever-one rentals stop "$VM_ID" --request-key demo-stop-01 --yes
ever-one rentals quote --kind vm --operation start --source-id "$VM_ID" --size c4 --seconds 60
ever-one rentals start --quote-id "$START_QUOTE" --max-nano-usd "$START_LIMIT" --request-key demo-start-01 --yes
ever-one rentals quote --kind snapshot --source-id "$VM_ID" --seconds 86400 --gib 32
```

Set `COPY_QUOTE` and `COPY_LIMIT` from the snapshot quote. After the simulated capture, use its ID as `COPY_ID`.

```sh
ever-one snapshots create --quote-id "$COPY_QUOTE" --max-nano-usd "$COPY_LIMIT" --request-key demo-copy-01 --yes
ever-one snapshots get "$COPY_ID"
ever-one rentals quote --kind vm --operation restore --source-id "$COPY_ID" --size c4 --seconds 60
ever-one snapshots restore --quote-id "$RESTORE_QUOTE" --max-nano-usd "$RESTORE_LIMIT" --request-key demo-restore-01 --yes
```

For a CI simulation supply an example repository and a job attempt. Only one simulation can use each repository and job reference pair. Set the quote, maximum and runner ID variables from the results.

```sh
ever-one rentals quote --kind runner --repository example/service --job-ref build-42-1 --size c8 --seconds 900
ever-one runners create --quote-id "$CI_QUOTE" --max-nano-usd "$CI_LIMIT" --request-key demo-job-01 --yes
ever-one runners list
ever-one runners cancel "$RUNNER_ID" --request-key demo-cancel-01 --yes
```

## REST and MCP

Use the same credential and workspace to estimate and confirm. For REST, prepend `/v1/compute` to each path. For the generic action API send `{"input":{...}}` to `POST /v1/actions/compute.rentals.quote` or the corresponding action. MCP clients list tools with `tools/list` and replace each dot with two underscores. The available tools depend on permissions.

| Operation | REST | MCP tool |
|---|---|---|
| Catalog and quote | `GET /rentals/catalog`, `POST /rentals/quote` | `compute__rentals__catalog`, `compute__rentals__quote` |
| Team usage | `GET /rentals/usage` | `compute__rentals__usage` |
| VM | `POST /rentals`, `POST /rentals/{id}/start`, `POST /rentals/{id}/stop` | `compute__rentals__create`, `compute__rentals__start`, `compute__rentals__stop` |
| CI job | `POST /runners`, `POST /runners/{id}/cancel` | `compute__runners__create`, `compute__runners__cancel` |
| Disk copy | `POST /snapshots`, `POST /snapshots/{id}/restore` | `compute__snapshots__create`, `compute__snapshots__restore` |
| Lists and details | `GET /rentals`, `GET /rentals/{id}` and equivalent paths for runners and snapshots | Append `__list` or `__get` to the matching tool family. |

A one-second estimate uses this MCP request.

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"compute__rentals__quote","arguments":{"kind":"vm","region":"test-1","imageId":"linux-test","size":"c4","seconds":1}}}
```

To accept a quote send its `quoteId`, a `requestKey` and `maxNanoUsd` as strings. Supply a resource ID in the REST path only. For stop or cancel use `requestKey` and pass `id` as an argument when using actions or MCP. After a lost response retry the identical request with the same key. This returns the original receipt. Use the get operation to read current state. Changed inputs under a used key conflict.

## Review an agent's order

Operators can require a signed-in manager to review automated orders by setting
`"compute": {"rental_simulation": true, "rental_agent_approval": true}` in the plugin
configuration. Restart the API and check for `agentApprovalRequired: true` in the catalog.
This option is off by default. It affects API keys, including CLI and MCP keys, assistant
actions and workflows. A manager can still place a simulation directly in the console.

1. Use a scoped key with `compute:read` and `compute:manage` to quote the exact operation.
   When the quote shows `approval` set to `required`, submit its ID for review.
2. In **Infrastructure → Rentals → Approvals**, a signed-in manager reviews the requester,
   resource details, quote ID, expiry and total. They can approve the exact request, reject
   it or withdraw approval before acceptance. A key, assistant, workflow or MCP client cannot
   decide. A manager can review a request made by their own key in a separate browser session.
3. Check the status using the original credential. While `pending`, wait for the manager.
   Only after `approved`, accept using that same credential, the quoted maximum and a fresh
   request key. Use the command for the specific VM, restart, CI job, snapshot or restore.
   A rejection is final. Request a new quote after a rejection or expiry.

```sh
ever-one rentals request-approval "$QUOTE_ID" --yes --json
ever-one rentals quote-status "$QUOTE_ID" --json
```

An agent uses `compute__rentals__request_approval` and `compute__rentals__quote_status`,
both with the quote's ID in `id`. When this policy is active, use a scoped API key for
MCP ordering. A browser session cannot place or approve an order through MCP.

| REST under `/v1/compute` | Input | Who can use it |
|---|---|---|
| `POST /rentals/quotes/{id}/request` | `{}` | Original automated caller with management access |
| `GET /rentals/quotes/{id}` | None | Original caller with read access |
| `GET /rentals/approvals` | None | Manager in a browser session |
| `POST /rentals/quotes/{id}/decide` | `decision` of `approve` or `reject` and `maxNanoUsd` equal to the quote total | Manager in a browser session |

Review never reserves credit, allocates a resource or extends the five-minute deadline.
Repeated requests keep the original status. Acceptance rechecks the budget and source
generation. Stop and cancellation stay available without another review. These decisions
apply only to the simulator and grant no permission to spend real funds.

## Set a shared limit for an account's keys

To practice delegation with a fixed budget, merge the following example into
`ONE_PLUGIN_CONFIG` and restart the API. This option also turns on manager review.
The catalog then reports `agentApprovalRequired` and `agentLimits`.

```json
{
  "compute": {
    "rental_simulation": true,
    "rental_agent_limits": {
      "per_order_nano_usd": 1800000,
      "budget_nano_usd": 2000000,
      "max_concurrent": 2,
      "max_seconds": 600
    }
  }
}
```

Each member gets the same limits in each team. All their personal API keys in that
team share one cumulative budget, including usage from older keys. Minting a new key
or changing the calendar month doesn't reset usage. The team budget still applies.

1. Give the agent a personal key explicitly scoped to `compute:read`, `compute:manage`
   and `compute:spend`. The member must hold the permissions in the workspace.
   An empty scope list cannot place an order. Use this key for the CLI, API or MCP.
   Built-in assistant and workflow identities cannot request or place limited orders.
2. Follow the [review steps](#review-an-agents-order). The manager needs both
   `compute:manage` and `compute:spend` for decisions and direct console orders.
   Direct human orders count toward the team budget only. Stopping a VM or cancelling a
   runner requires management access and stays available without spending access.
3. Use exactly the approved `totalNanoUsd` as `maxNanoUsd`. A changed policy requires
   a new quote and decision. The server checks availability again on acceptance.
4. Open **Your API keys in this team** or run `ever-one rentals usage --json`.
   The `agentBudget` section shows your keys' combined accrued and held amount,
   available balance and active interval count. It never names a key.

For example, one 600-second c4 request reserves $0.0018 of the sample $0.002
budget. A second such order cannot fit, even with separate approvals. Stopping after
exactly 61 seconds leaves $0.000183 accrued and $0.001817 available. VM starts,
restores, runners and retained snapshots also count. No money changes hands.

Use positive integer limits. The per-order amount cannot exceed the account budget,
which cannot exceed 100,000,000,000 nano-USD. Choose 1–256 simultaneous intervals and
1–2,678,400 seconds per interval. Invalid limits prevent startup. Omit
`rental_agent_limits` to use the ordinary simulation settings.

## Limits and usage

Open **Usage** or run `ever-one rentals usage --json` to check the team balance.
Accrued usage plus the remaining holds plus available credit equals the test
budget. To check a single reservation, find its `operationId` in the JSON
response. Each restart has its own operation even when the VM ID stays the same.
Add `accruedNanoUsd`, `heldNanoUsd` and `releasedNanoUsd` for that operation
to recover the original quote total.

After a timeout, retry with the **same request key and the same inputs**. A retry
returns the original response, which may still say `queued`. Check usage for
the current state. If the order still fails, give the operator the operation
ID or the quote ID. Keep API keys private.

The JSON response splits total accrued usage into whole cents and a remainder in nano-USD. For example, 3,334 seconds across two c4 intervals at 3,000 nano-USD per second totals 10,002,000 nano-USD. That is one cent plus 2,000 nano-USD. The simulator preserves that remainder across intervals and never rounds a job up to a cent.

The Usage tab and the `periods` array group accrued usage by UTC calendar month, newest first. Each month shows the VM, CI runner and snapshot amounts separately. Unused holds are excluded. Months with zero accrued cost are omitted. A second that spans midnight counts only once, in the month where it began.

In the API, `accruedNanoUsd` is the cost of the month alone. Add `openingRemainderNanoUsd` from the last active month to determine `wholeCents` and the new `remainderNanoUsd`. For example, if December ends with 9,999,000 nano-USD and January adds 3,000, the January row shows one whole cent and carries 2,000 nano-USD forward. These are simulated amounts. No invoice is created.

- VMs and snapshot retention run for up to 31 days per order. CI jobs run for up to six hours. Elapsed time rounds up once to the next second. A zero-length interval costs zero.
- The snapshot quote shows the maximum for your chosen GiB limit. A queued capture holds that full amount. Delivery releases the difference between the maximum and the cost of retaining the original disk size. Restoring preserves the original copy.
- The example budget is shared across the team's simulation history. Completed usage and remaining holds both count. There are at most 256 saved intervals per team, including restarts. Up to 32 unexpired quotes per caller and 256 per team can be outstanding. Use a dedicated test workspace for extended trials.
- A simulated hold or charge never affects the [billing wallet or invoices](/billing). Connecting an external provider remains a separate operation with its own charges and permissions.
