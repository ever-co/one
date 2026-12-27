# Spec H61: Operations workflows — deploy, back up, check, roll back, on a push, a schedule or an incident

**Parents:** [H02](../023-durable-programs/spec.md) (runs are programs), [H49](../070-environments-release-flows/spec.md) (release flows, built on this engine), [H10](../031-releases-deployments/spec.md), [H15](../036-backups-restore/spec.md), [H16](../037-observability/spec.md), [H17](../038-notifications/spec.md), [H19](../040-jobs/spec.md), [H23](../044-access-control/spec.md), [H52](../073-ai-operator-agent-access/spec.md), [H59](../080-discovery-adoption/spec.md).

---

## 1. What this adds

A person describes what should happen and when: "on a push to main: back up the database, deploy, check the site,
and if the check fails roll back code and data and tell me". H49 describes flows for releases between environments;
operations need the same engine, reaching everything One knows, adopted things included. H61 owns **the workflow
document, its engine and its two extension seams**; H49 keeps release-flow semantics (promotion, gates, protected
environments) and builds them as steps and triggers of this engine.

| Piece | Where |
|---|---|
| The workflow document (`ever-flow/v1`): triggers, steps, edges on success and on failure, conditions, placeholders | new `crates/contracts/flow` (T1), JSON Schema, canonical form |
| The `flow-step` contract: a step kind is a plugin's registration (inputs schema, what it needs, how it runs, whether it can be undone) | `crates/contracts/flow` |
| The `flow-trigger` contract: a trigger kind is a registration over an event topic, a schedule or a hook | `crates/contracts/flow` |
| The `flows` plugin: definitions with versions, runs as durable programs, history, replay, cancel, limits | new plugin `flows` (`p_flows`, ids `wfl_`, `wfr_` run) |
| Step and trigger providers shipped first | small plugins `flow-steps-core`, and registrations inside the plugins that own the action (`deployments`, `backups`, `discovery`, `observability`, `notifications`) |
| Two editors over one document: a list in plain language and a canvas | `packages/plugins/flows` |
| A template library | `flows` (templates are documents with inputs) |

## 2. User scenarios

1. **Push → back up → deploy → check → roll back (P1).** As in the summary; the run page shows each
   step live, the failed check, the rollback of code and data (an addition to H10), and the notification.
2. **A schedule (P1).** Every night at 02:00 in the workspace's time zone: back up three databases, then report.
3. **An incident (P1).** When a service is reported down and a check confirms it for two minutes: restart it; if it
   is still down, open a fix proposal for a person (H52). Nothing fires during a maintenance window (decision 8).
4. **An adopted thing (P1).** The same workflows run on an adopted Compose project or host service: steps use
   H59's verbs; a step the thing cannot do is refused when the workflow is saved, not when it runs.
5. **Both editors (P1).** A person builds a workflow in the list editor ("When… Do… If it fails…"), opens it on
   the canvas, adds a branch, and returns to the list: one document, no loss.
6. **An approval (P2).** A step waits for a named role to approve (with the plan of what follows) before a deploy
   to a protected environment (H23).
7. **Replay (P2).** A failed run is replayed from the failed step with the same inputs after a fix.

## 3. Decisions

1. **A new contract and a new plugin.** `flows` owns definitions, runs and surfaces and depends on no plugin. A
   step or trigger kind is **registered by the plugin that owns the capability** (`deployments` registers
   `deploy` and `rollback`; `backups` registers `backup` and `restore`) into the `FlowSteps` and `FlowTriggers`
   slots; removing a plugin removes its kinds, and a document that uses a missing kind is shown as "needs
   plugin …" and cannot run.
2. **The document** is data: `name`, `inputs` (typed, with defaults), `triggers[]` (`kind`, `filter`), `steps{}`
   keyed by id (`kind`, `with` inputs, `on`: the resource, node or group it acts on, `timeout`, `retry`), and
   `edges[]` (`from`, `to`, `when`: `success`, `failure`, `always`, or an `if` step's `true` and `false`). It is
   a directed acyclic graph; validation refuses cycles, unreachable steps, unknown kinds, inputs that do not match
   the kind's schema, and a verb the target cannot do. Stored canonically, versioned on every save (a run pins the
   version it started with); import and export as a file; it never contains a secret value (references through
   H09).
3. **Placeholders**: `{{trigger.*}}` (the event: commit, branch, resource), `{{inputs.*}}`, `{{steps.<id>.*}}`
   (declared outputs of an earlier step), `{{workspace.*}}`. Resolved at step start; an unresolved placeholder
   fails validation, not the run.
4. **Triggers shipped first:** `push` (branch and path filters; H08), `schedule` (cron in a time zone; H19's
   schedule contract), `manual` (with inputs), `webhook` (a signed address), `deployment.finished`
   (success or failure; H10), `service.down`, `service.crash_loop`, `monitor.down`, `monitor.up` (H16),
   `node.offline`, `node.disk_full` (H04, H16), `backup.failed` (H15), `discovery.item.found|gone` and
   `certificate.expiring` (H59). Event triggers consume the outbox as a durable consumer, with a debounce window
   and a per-workflow concurrency rule (`one at a time`, `queue`, `skip while running`).
5. **Steps shipped first:** `deploy` (a commit, or the latest), `rollback` (code, or code and data), `promote`
   (H49), `backup`, `restore`, `copy data` (H49), `restart`, `start`, `stop`, `reload` (H05, or H59's verbs on an
   adopted thing), `run command` (in a resource, with H18's audit), `check` (an HTTP, TCP or certificate probe, or
   an existing uptime monitor), `wait` (a duration, or until a check passes), `if` (a condition over placeholders
   with `true` and `false` edges), `notify` (H17), `http request` (to declared hosts only), `approve` (H23),
   `ask the operator` (H52: opens a proposal, never applies one), `run workflow` (a child).
6. **A run is a durable program** (H02): one step is one program step with its idempotency key; a crash resumes;
   cancel stops the step on the node as well; retries per step with back-off; a step declares whether it can be
   undone and how. `on failure` edges are ordinary edges, so "roll back if the check fails" is drawn, not implied.
7. **Runs act as the workflow, with the rights of the person who last saved it**, never more: saving a workflow
   that contains a step the saver may not do is refused (H23). Manual runs also need the runner's right to run it.
   Every action taken records the workflow, the run and the step as provenance (H52 fields).
8. **Maintenance and silence:** event triggers are held while their target is in a maintenance window (H01 decision 28)
   and released or dropped at its end by the trigger's rule; a workflow can be paused; a run started by an event on a
   source's first discovery scan is suppressed (H59 decision 17).
9. **Limits** (plan quotas, H24): steps per workflow 50, concurrent runs per workspace, run history 90 days, run
   log 256 KiB per step, a command's output is redacted (H09 redactor) before it is stored.
10. **Two editors, one document.** The list editor shows the main path as numbered sentences with "if this fails"
    under each step; the canvas shows the graph. Both edit the same canonical document; a document the list cannot
    express (more than one branch level) opens there read-only with a link to the canvas.
11. **Templates** are documents with inputs and an audience tag, shipped by plugins (the ones that own the steps)
    and by the workspace; the first set covers: deploy on push with a check and rollback, nightly backup, restart
    on crash, certificate expiry reminder, disk-full clean-up proposal, weekly update window, copy production to staging
    (H49).
12. **Surfaces:** actions `flows.list|get|save|validate|run|cancel|replay|pause|export|import`,
    `flows.runs.list|get`, `flows.kinds` (the registered steps and triggers with their schemas: what the editors
    and agents read); REST `/v1/flows/…`; CLI `ever-one flows …`; MCP tools; console. Permissions
    `flows:read|write|run`.

## 4. Acceptance criteria

- **A-H61-1** The schema and validator: every refusal in decision 2 with a control; canonical form is stable.
- **A-H61-2** Scenario 1 on fakes (`workload-fake`, a fake backup provider, a scripted check): the success path,
  and the failure path ending in rollback and one notification.
- **A-H61-3** A crash after every step resumes to the same end and runs no step twice (H02 harness).
- **A-H61-4** Cancel reaches a running node command (the fake records the cancel).
- **A-H61-5** An event trigger fires once per event after its debounce, respects the concurrency rule, and is held
  in a maintenance window (control: outside the window it fires).
- **A-H61-6** A workflow saved by a person without the right for one of its steps is refused; a run never does
  more than its saver may.
- **A-H61-7** A plugin that registers a step kind can be switched off: the build is green, documents using the
  kind are marked, nothing runs.
- **A-H61-8** The list editor and the canvas round-trip the same document byte for byte; both render at 1470×695
  and 390 px, light and dark.
- **A-H61-9** A step on an adopted thing uses H59's verbs and is refused at save when the thing cannot do it.

## 5. Not in this spec

Release flows between environments, gates and protected environments (H49, as steps and triggers here); jobs that
run inside a resource's image (H19); the operator's reasoning (H52); the actions the steps call (their specs).

## 6. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H61-1 | H49's flow document | H49's flows are `ever-flow/v1` documents; its decisions about gates and promotion are step and trigger kinds. |
| Q-H61-2 | A coding agent as a step (opens a pull request with a fix) | Not in v1 (it needs a sandbox, H52 and H45); the step kind is reserved as `agent task`. |
| Q-H61-3 | Running a command on a node itself (outside any resource) | Not in v1: commands run in a resource. |
| Q-H61-4 | Workflows as files in the repository (`.ever/flows/*.yml`) | Import and export in v1; Git sync with H48's config-as-code. |
| Q-H61-5 | Stopping another person's run, by hand or through `one_at_a_time` superseding a queued run | Allowed to whoever may start the workflow: `flows.run`, `flows.replay` and `flows.cancel` all need `flows:run`, and its holder may cancel any run of the workspace, so superseding gives nobody a right they lack. A superseded run is stopped by the platform through the cancel path, audited `flows.cancel` with the start that superseded it; a child run is never superseded. |
| Q-H61-6 | What a workspace's limit of runs at once (`max_concurrent_runs`) counts | Runs that act: a workflow's runs act one at a time, so one per workflow whose front run is running or about to run, a run waiting on its child included. Not a run queued behind a run of its own workflow (at most 20 per workflow, then `queue_full`), nor one waiting on a person (an `approve` step: at most one per workflow, ending by its timeout, 24 h by default and 7 d at most). At the limit, a start whose workflow already has a run acting is not refused: it only queues behind that run, which adds no run that acts, so a busy workflow keeps its events (bounded by the same 20); a `skip_while_running` workflow keeps its own rule there (409 by hand, `skipped` (`running`) for a trigger). Parents that wait on one shared child which itself waits on a person each count as acting. |
| Q-H61-7 | Skipped and refused runs of a noisy source | Repeats of the same trigger, key and reason within the debounce window (or one minute) are gathered into one run with a count (`repeats`), so a workspace at its limit gets one row a window, not one per event. |
| Q-H61-8 | A schedule that names a local time the clock skips (spring forward) or repeats (fall back) | A fixed time (minute and hour fields of single values or lists of them: `30 2 * * *`, `0 1,2 * * *`) fires exactly once on each day it names: on the day of a skip at the first instant after the skip (02:30 fires at 03:00), so a daily job keeps its one run a day; on the day of a repeat on its first pass only. Every other schedule is an interval (`*/15 * * * *`, `0 * * * *`, and a range of hours such as `0 1-2 * * *`): it follows real elapsed time, so a skipped time does not exist and does not fire, and a repeated one fires on both passes (`0 1-2 * * *` fires 01:00 twice on the day the clock goes back), which keeps `*/15` 15 minutes apart and `0 * * * *` an hour apart. A schedule that names no zone runs in UTC. The rule sits in one place, `ever_one_schedule_api`, which jobs share (spec 040 decision 4). |

## 7. Constitution check

I (step and trigger kinds are registrations of the owning plugins; the engine knows none by name) ✓ · II ✓ · III
(documents hold references, never values; run logs redacted) ✓ · IV (runs are live; mutations are requests) ✓ · V ✓ ·
VI ✓ · VII (crash harness, controls) ✓ · VIII ✓ · IX ✓.
