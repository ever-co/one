---
title: "Operations"
description: "Long-running operations that survive restarts: see where each one is, answer it, or cancel it from the dashboard, the API, the CLI or an AI assistant."
sidebar_position: 11
---

## Long-running operations

Some work on Ever One™ takes longer than one request: a build, a rollout, maintenance on a server. Each of these runs as an **operation** (a *program* in the API). An operation is a series of steps, and it saves its progress after every step. If the platform restarts mid-operation, the operation carries on from the step where it stopped. Work that already finished is not done again.

Every operation has:

- **a kind**, which says what it does (for example `hello.wave`, the reference operation);
- **a status**:

  | Status | Meaning |
  |---|---|
  | `running` | It is working on a step. |
  | `waiting` | It is paused, and the dashboard says why (see below). |
  | `succeeded` | It finished. |
  | `failed` | It stopped with a reason. |
  | `canceled` | Someone cancelled it. |

- **a timeline**, which lists each step with its start and end, its attempts and its last error.

A waiting operation is in one of these situations:

- **for a person:** it asks someone to act, and continues when they *answer* it;
- **for its parts:** it waits until its sub-operations finish;
- **for a maintenance window:** disruptive work only starts inside the window set for it;
- **retrying:** a step failed for a reason that may pass, so it tries again after a growing pause;
- **queued:** another operation is already working on the same thing, so this one waits its turn.

### In the dashboard

**Operations** (under Activity in the sidebar) lists the team's operations, newest first: what it is in words (with its kind, such as `deployments.rollout`, under it), what it acts on (a resource links to its page), its status as a chip (an icon and the word: Running, Waiting, Succeeded, Failed, Canceled; see [the console's status words](/platform/console#status-words)) with why it waits or why it failed, and its current step. Filter by status ("Running or waiting" is the usual one), kind, or the id of what it acts on; the filters are in the address, so a filtered list can be shared. **Show more** reads further back, up to the newest 200. **Cancel** asks why (the reason goes to the audit log) and stops the operation at its next step; if it has its own clean-up (releasing a builder, removing what it half-created), the clean-up runs before it ends `canceled`.

Open one to see its timeline step by step, its details (id, what it acts on, which part of the platform runs it, attempts, deadline, when it ended), how it ended (its outcome), and the command that prints the same timeline. An operation waiting for a person or for its window has **Resume now**.

Everything updates live; you don't need to reload.

**Activity**, the button with the pulse icon in the header, counts the operations running or waiting in the team. It opens a panel with them and the last ones that finished, each linked to its page. When an operation you started ends, a message says so on whatever page you are on.

### Who can do what

| Action | Who |
|---|---|
| See a team's operations | Members with `programs:read`: every role, viewers included. |
| Cancel an operation, or answer one that waits for a person | Members who hold the permission that kind of operation names (for `hello.wave`, `hello:write`). |

Every cancel and every answer is recorded in the team's audit log, together with the reason given.

Someone outside the team sees no trace of its operations; the API answers `404`.

### From the API

| Request | Does |
|---|---|
| `GET /v1/programs` | Lists the active team's operations. Filters: `?subject=`, `?status=active` (or one status), `?kind=`, `?limit=`. |
| `GET /v1/programs/{id}` | Shows one operation. |
| `GET /v1/programs/{id}/events` | Shows its timeline. |
| `POST /v1/programs/{id}/signal/{name}` | Sends it a signal, with an optional body `{"reason": "…"}`. `cancel` stops it; `wake` answers it when it waits for a person. |

The same actions are listed at `/v1/actions`: `programs.list`, `programs.get`, `programs.events`, `programs.signal` and `programs.cancel`. They are also MCP tools, so an AI assistant can use them. Live changes arrive on the real-time topic `programs:{team id}`. An event on that topic carries the operation's id, kind, subject, step, status and attempt, and never its internal state.

### From the CLI

With `ONE_URL` and `ONE_API_KEY` set:

```bash
ever-one programs list --status active
ever-one programs get prg_…
ever-one programs events prg_…
ever-one programs cancel prg_… --reason "wrong release"
ever-one programs signal prg_… wake
```

### For operators

**How long operations are kept.** A finished operation is kept for 30 days, and a failed one for 90 days. The timeline entries of an operation are kept for 7 days. Every worker removes older ones once an hour.

**Metrics.** `/metrics` also reports the operations, in the Prometheus text format:

| Metric | Type | Meaning |
|---|---|---|
| `one_programs_running` | gauge | Operations working on a step now. |
| `one_programs_waiting` | gauge | Paused operations, including queued ones. |
| `one_programs_overdue` | gauge | Operations past a soft deadline that have not caught up yet. |
| `one_program_step_seconds{kind,label}` | histogram | How long the steps took, by kind and step. |
| `one_program_lease_delay_seconds` | histogram | How long a due operation waited before a worker took it. |
| `one_program_leases_expired_total` | counter | Operations taken over from a worker that stopped answering. |

The gauges cover the whole installation. The other three count only the steps that the answering process ran. So they appear on a `serve --with-worker` process. A separate `ever-one worker` serves no `/metrics`.

**Pages that close themselves.** An operation that misses a soft deadline sends `program.overdue` once. When it moves on to its next step, or ends, it sends `program.recovered`, which closes that page. So each incident pages once and resolves itself.

**Dead-man heartbeat.** To learn when no worker runs operations at all, give the installation a heartbeat URL from an uptime service:

```bash
ONE_PLUGIN_CONFIG='{"programs": {"heartbeat_url": "https://uptime.example.com/ping/…"}}'
```

One operation for the whole installation, `programs.heartbeat`, then calls the URL every minute. When the calls stop, the uptime service alerts you. The heartbeat is off while the URL is unset. The URL must be `https` to a public address. A local installation may also use `http` to a local host. To reach a monitor on a private network, add `"allow_private": true`. If the URL is refused, the server does not start, and its log says why.
