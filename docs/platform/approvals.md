---
title: "Approvals"
description: "Protect an environment: how many people must approve a deploy or a delete, who may, which branches may ship, freezes, waits, recent sign-in, overrides and cancels."
sidebar_position: 3
---

An environment can have an **approval rule**. While it has one, a deployment to it, or a delete there, waits for people to approve it. An environment with no rule needs no approval, even a protected one such as production: you opt in.

Every approval, rejection, override and cancel is recorded in the [audit log](/platform/audit) and announced on the team's `approvals` topic.

## The rule

One rule per environment, set by holders of `approvals:manage` there (admins and owners, or a binding with the `admin` level):

| Field | Meaning |
|---|---|
| `required_approvals` | How many distinct people must approve, never the requester: 0 to 5. |
| `approvers` | Who may approve: members and groups, as `{"account": id}` or `{"group": id}`. Service accounts never approve. Empty: anyone holding `deployments:approve` there. |
| `deployers` | Who may deploy here. Empty: anyone holding a deploy permission there. |
| `allowed_refs` | The Git refs a release may come from, as globs (`["main"]`). A release from any other ref is refused outright. |
| `require_checks` | Commit checks that must be green; otherwise the deployment is refused. |
| `wait_minutes` | Minutes to wait after the last approval before it goes ahead: 0 to 1,440. |
| `recent_auth_minutes` | An approval counts only from someone who signed in, or proved a [second factor](/platform/access#second-factors), within this many minutes: 0 (off) to 1,440. |
| `freeze` | Periods `{from, to, reason}` in which nothing deploys here, manual deploys included. |
| `timeout_hours` | How long a deployment waits for its approvals: 1 to 720 (72 by default). |
| `applies_to` | What the rule holds: `deploy`, `promote`, `rollback`, `delete`, `rollout-wave`, `bulk-delete`, `restore`. By default, `deploy`, `promote` and `rollback`. |
| `rollback_without_approval` | A rollback to a release that already ran here needs no approval (true by default). |

```bash
ever-one approvals rules set <environment-id> \
  --rule '{"required_approvals":2,"allowed_refs":["main"],"recent_auth_minutes":15}'
ever-one approvals rules get <environment-id>
ever-one approvals rules delete <environment-id>
```

The REST route is `PUT /v1/approvals/rules/{environment}`, with the rule as its body (`GET` and `DELETE` likewise).

## Deployments

A deployment to an environment with a rule stops at its **approve** step until enough approvals arrive. The rule's approvers (or holders of `deployments:approve`) decide through the API, the CLI or MCP. Each person counts once, and the person who started the deployment never counts. A rejection ends it.

## Deletes and other actions

When a rule's `applies_to` includes `delete`, deleting a resource or the environment answers **409 `approval-pending`**, naming the request it waits for. Asking again returns the same request. Once the request is approved, the same delete goes ahead.

Each approval is used once. A request is tied to the plan it was made for: a different delete voids it, and it needs a new approval.

## Requests

A request moves from `pending` to one of these states:

| State | Meaning |
|---|---|
| `approved` | Enough people approved it; the action may go ahead. |
| `used` | The action it approved has run. |
| `rejected` | Someone who may decide rejected it. |
| `expired` | Nobody decided in time. |
| `void` | A different plan replaced it. |
| `canceled` | Its requester, or someone who manages the environment, canceled it. |

```bash
ever-one approvals list --state pending
ever-one approvals get <request-id>
ever-one approvals approve <request-id> --comment "checked the plan"
ever-one approvals reject <request-id> --comment "wrong branch"
ever-one approvals cancel <request-id>
```

The REST routes are `GET /v1/approvals/requests[?state=]`, `GET /v1/approvals/requests/{id}`, and `POST /v1/approvals/requests/{id}:approve`, `:reject` and `:cancel`. You see the requests of environments you can read.

### Who decides

A person decides, never an assistant or the platform acting for one, and never a service account. Where the rule sets `recent_auth_minutes`, an API key is refused, so the CLI and MCP cannot approve there. Approve from a browser session instead, after signing in again or proving a second factor if your sign-in is older than the rule allows.

## Overrides

Someone who manages the environment (`approvals:manage`) can, as a person and with a typed reason of at least 20 characters:

- **Override a request:** it goes ahead without the approvals it waits for.

  ```bash
  ever-one approvals override <request-id> --reason "hotfix for the checkout outage, approved by phone"
  ```

- **Lift a freeze for a while:** 60 minutes by default, a day at most. This is possible only while a freeze is in force or starts within that time. The rule's approvals are still asked for.

  ```bash
  ever-one approvals rules override <environment-id> --reason "security patch during the release freeze" --minutes 30
  ```

Overrides are audited as `approval.overridden`, with the reason, and announced like every decision.

## Reference

| Action | REST | CLI |
|---|---|---|
| `approvals.rules.get\|put\|delete` | `/v1/approvals/rules/{environment}` | `ever-one approvals rules get\|set\|delete` |
| `approvals.rules.override` | `POST /v1/approvals/rules/{environment}:override` | `ever-one approvals rules override` |
| `approvals.requests.list\|get` | `GET /v1/approvals/requests[/{id}]` | `ever-one approvals list\|get` |
| `approvals.requests.approve\|reject\|cancel\|override` | `POST /v1/approvals/requests/{id}:approve` (and so on) | `ever-one approvals approve\|reject\|cancel\|override` |

Every action is also an MCP tool. Deleting a rule, both overrides, and cancel are marked destructive, so an assistant asks first. An assistant cannot approve, reject or override.
