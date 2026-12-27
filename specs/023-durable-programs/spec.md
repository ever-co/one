# Spec H02: Durable programs — state machines that survive every restart

**Parents:** D-H0 ([H01](../022-resource-model/spec.md) §0); [target architecture](../hosting/01-target-architecture.md)
§2 principle 1 and §4.1.

---

## 1. What this adds

Hosting is a long chain of slow, failure-prone operations against the outside world: create a server, wait for it
to boot, open SSH, install an agent, pull an image, roll out three replicas, wait for health, switch traffic, drain
the old ones, renew a certificate, fail over a database. The job queue runs single jobs at least once; it does not
remember where a multi-step operation stopped. **Programs** do.

| Piece | Where |
|---|---|
| The program engine: definitions, instances, steps, leases, semaphores, children, retries, deadlines, cancellation | new T2 crate `crates/programs` (beside `crates/audit`, `crates/realtime`) |
| Tables `one_program`, `one_program_semaphore`, `one_program_event` | core migration set (`crates/programs/migrations`) |
| The worker loop, built on `one_job` claims | `crates/programs::worker`, started by `ever-one serve --with-worker` and `ever-one worker` |
| The reconcile pattern (desired vs observed, periodic checkup) as a library helper | `crates/programs::reconcile` |
| Program views for staff and for owners of the resource | `GET /v1/programs/{id}` (a **core** route served by `crates/http-api`, like other core routes, so it is the exception to the plugin rule `/v1/<plugin id>/…`), topic `programs`, console panel |

## 2. User scenarios

1. **A worker dies mid-rollout (P1).** A rollout program is at step `wait_healthy` for replica 2 of 3 when the
   worker process is killed. Another worker claims the program after its lease expires and continues at
   `wait_healthy`; replica 1 is not redeployed. *Test:* kill -9 in an integration test at every step boundary;
   the observable side effects (fake target calls) happen exactly once per step.
2. **A user cancels (P1).** A user cancels a build that is waiting for a builder. The program receives the
   `cancel` semaphore at its next step boundary, runs its compensation step (release the builder slot) and ends
   `canceled`. *Test:* cancel at every step; no slot leaks.
3. **Two operations on one resource (P1).** A deploy and a delete on the same resource are requested together. The
   resource's program serialises them: the delete waits for the deploy's step boundary, then the deploy is
   superseded. *Test:* concurrent requests; final state = deleted; no orphaned containers on the fake target.
4. **An operation is stuck (P2).** A step exceeds its deadline (waiting for a server to boot for 15 minutes). The
   program raises an event `program.overdue`, keeps waiting up to its hard limit, then fails with a reason the
   console shows. *Test:* fake clock.

## 3. Decisions

### 3.1 Model

1. **A program definition** is Rust code: `impl Program for RolloutProgram { const KIND: &str =
   "deployments.rollout"; type State: Serialize + DeserializeOwned; async fn step(&self, cx: &mut StepCx<'_>,
   state: &mut State) -> StepResult; }`. `StepResult` ∈ `Next(label)`, `Wait { until, poll }`, `WaitChildren`,
   `Call { kind, state, then }` (decision 6a), `Done(outcome)`, `Fail(reason)`; `until` is `At(time)` or
   `Window(MaintenanceWindow)` (decision 9a). The label names the next step; `step` dispatches on it. Because `step`
   must return a `StepResult`, a step that ends without flow control does not compile.
2. **A program instance** is a row: `one_program (id prg_…, kind, owner_plugin, subject (e.g. res_…),
   workspace_id, label, state jsonb, status (running|waiting|succeeded|failed|canceled), parent_id, attempts,
   lease_owner, lease_until, next_run_at, deadline_at, hard_deadline_at, created_by, created_at, updated_at,
   ended_at, outcome jsonb)`.
3. **Each step is a transaction boundary.** The engine loads the row `FOR UPDATE` under the lease, runs the step
   with a transaction handle for the plugin's own writes, then writes the new label/state, the outbox event and
   (when the step says so) an audit row, and commits. External side effects (a provider API call, an agent command)
   must be **idempotent** by an idempotency key the engine provides: `cx.idempotency_key()` = `<program id>:<label>:
   <attempt-independent counter>`, so a retried step repeats the same call, which the provider or agent
   de-duplicates (the provisioner's idempotency label of PS §3.3 is the precedent).
4. **Leases**, not long claims: a worker holds a program for `lease = 120 s`, renewed every 30 s by heartbeat while a
   step runs (the provisioner's leased-job pattern, so the code base has one lease pattern, Q-H02-2). A lease past
   `lease_until` may be taken by any worker. `one_job` is used only to wake a program (`kind = 'programs.run'`,
   payload the program id); the program row, not the job, is the source of truth.
4a. **Wake-ups by `LISTEN/NOTIFY`, not polling:** starting a program, signalling it, a child ending and a lease release
    `NOTIFY one_program_wake` with the program id (One fans `LISTEN/NOTIFY` out across `serve` replicas). Each worker
    keeps the earliest `next_run_at` it knows and sleeps until then or until a notification; a sweep every 10 s claims
    due rows from anyone (missed notifications, a dead replica's expired leases). No 1 s polling loop.
4b. **Step budget (watchdog):** a step runs under a budget (default 5 minutes, per label up to 30 minutes; it must
    `Wait` for anything longer). Outbound calls take their timeouts from the remaining budget; at the budget the step
    future is dropped, nothing is committed and the attempt counts as `Transient`. A worker whose heartbeat fails
    drops its running steps at once, so a lease is never used after it expired.
5. **Semaphores** are named counters on a program (`one_program_semaphore (program_id, name, count, updated_at)`).
   Anyone with the right permission increments one (`cx.signal(program, "cancel")`); the program reads and
   decrements them at step boundaries (`cx.take("restart")`). Built-in names: `cancel`, `checkup`, `wake`. A
   program declares the names it accepts; signalling an undeclared name is an error. `signal` increments the counter
   and pulls `next_run_at` forward to now in the same statement (then notifies, decision 4a); at step start the
   engine snapshots the counts and at commit decrements only what it snapshotted, so a signal that arrives during a
   step is never lost and never applied twice. Outside actors only signal; the owning program decides what to do.
6. **Children:** `cx.start_child(kind, subject, state)` creates a child program in the same transaction;
   `WaitChildren` resumes the parent when every child has ended; the parent reads children's outcomes. Failing
   children fail the parent unless the parent handles the outcome.
6a. **Inline sub-programs (call/return):** `StepResult::Call { kind, state, then }` runs another definition's steps on
    the **same row**: its frame (kind, label, state, attempts) is pushed on the row's frame stack, it runs under the
    caller's lease and exclusivity, and its `Done(outcome)` pops the frame and resumes the caller at `then` with the
    outcome (`Fail` pops into the caller's error handling). Children (decision 6) are for parallel or separately
    cancellable work; calls compose small programs (a bootstrap reusing an engine-install program, for example)
    without one giant definition.
7. **One active program per (subject, exclusive kind group).** A program definition declares an exclusivity group
   (e.g. `resource-lifecycle`); starting a second program for the same subject in the same group either queues it
   (`On conflict: Queue`, used by deploy-after-deploy: a newer release waits for the running rollout, H10 decision 2),
   supersedes the running one at its next boundary (`Supersede`, used when a delete or a user's cancel must end it),
   or is refused (`Refuse`).
8. **Retries:** a step returning an error is retried with jittered exponential back-off (base 2 s, cap 5 min) up to
   the step's `max_attempts` (default 10); the attempt count resets when the label changes. Errors are typed:
   `Transient` (retry), `Permanent` (fail now), `NeedsHuman` (status `waiting` with reason, an owner notification
   via H17, resume on `wake`).
9. **Deadlines:** a soft deadline per program (and optionally per label) raises `program.overdue` once; the hard
   deadline fails the program with `deadline_exceeded`. The fake clock in `crates/test-utils` drives both in tests.
9a. **Maintenance-window gate:** `Wait { until: Window(w) }` (`MaintenanceWindow`, H01 decision 28) parks the program as
    `waiting` with reason `window` and `next_run_at` = the window's next opening; when it resumes, `cx.window_left()`
    says how long the window still lasts, so a step that cannot finish inside it waits for the next opening instead of
    starting. A `wake` signal skips the wait ("run now"; it needs the program's `wake` permission and is audited with
    the reason). Every disruptive maintenance program waits through this one gate: H26 node maintenance, H28 cluster
    upgrades, H29 database maintenance, H30 host patching, H31 VM host work; H10's deploy windows use it too. Waiting
    in a window does not count toward the soft or hard deadline.
10. **Compensation:** a definition may declare `on_cancel` and `on_fail` labels; the engine runs them before ending
    (e.g. release a builder slot, destroy a half-created server only if the program created it — the provisioner's
    "never delete what you did not create" rule).
10a. **Request handlers never act on targets.** An action reached over REST, CLI, MCP or the console writes desired
     state, starts a program or signals one, inside its transaction; only program steps call providers, targets and
     agents. Read-only paths are the declared exceptions: log follow and ranges (H16), metrics queries, plan dry runs
     (H03), and console session rendezvous (H18), none of which changes anything. A route-enumeration test with
     call-counting fakes proves it (A-H02-10).

### 3.2 Reconcilers

11. **The reconcile helper** turns a desired/observed pair into a long-lived program per subject: `checkup` is
    signalled on every desired-state change (a resource `generation` bump, H01) and on a periodic timer (default
    5 minutes, jittered; the provisioner's interval), and the program converges then waits. Drift that the
    program may not fix (an orphan it did not create) is reported as an event, never deleted (spec 018 decision 11).
12. **`observed_generation`** (H01 decision 7) is written by the reconcile helper only after the target reports
    convergence for that generation.

### 3.3 Visibility

13. **Every transition emits an outbox event** `program.transition { id, kind, subject, label, status, attempt }`
    (allow-listed fields; state is never published). Topic `programs` is workspace-scoped for programs with a
    workspace, staff-only otherwise.
14. **The console** shows, on every resource page, the active program's steps as a timeline (label, start, end,
    attempts, last error message) and a Cancel button where the program accepts `cancel`.
15. **Metrics:** gauges `one_programs_running`, `one_programs_waiting`, `one_program_step_seconds` (histogram per
    kind/label), `one_programs_overdue`, `one_program_lease_delay_seconds` (due → claimed, histogram),
    `one_program_leases_expired_total`; the existing `one_consumer_lag_seconds` pattern.
15a. **Pages that resolve themselves, and a dead-man heartbeat:** `program.overdue` is emitted once per (program,
     label) and followed by `program.recovered` when the program reaches its next label, so H17 can open and close one
     page per incident. A singleton program `programs.heartbeat` (exclusivity group `singleton`) calls the URL in the
     installation setting `programs.heartbeat_url` every minute (off when unset), so an outside uptime service
     notices when no worker is running programs at all.
16. **Retention:** ended programs are kept 30 days (events 7 days), then pruned by a schedule; failed ones 90 days.

### 3.4 Migration of existing loops

17. **New code uses programs from day one.** Existing loops (the provisioner reconciler, server job delivery, the
    hosting build flow) are **not** rewritten by this spec; each migrates when a later spec touches it (H04 for
    server jobs, H21 for hosting), keeping its behaviour and tests.

## 4. Plugin and crate surface

| Crate | Tier | Change |
|---|---|---|
| `crates/programs` | T2 | new: engine, worker, reconcile helper, test harness (`ProgramHarness` with fake clock and crash injection) |
| `crates/plugin-api` | T1 | `fn programs(&self) -> Vec<Arc<dyn ProgramDefinition>>` on `Plugin`; capability `ProgramsRun` |
| `crates/plugin-host` | T3 | registers definitions; refuses duplicate kinds; starts the worker with the job workers |
| `crates/http-api` | T1 | core routes `GET /v1/programs/{id}`, `POST /v1/programs/{id}/signal/{name}` (permission from the definition); the core programs crate serves them, so they sit outside the `/v1/<plugin id>/…` rule |
| `crates/server` | T5 | worker wiring; `ever-one programs list|get|signal` |
| `packages/runtime` | — | `ProgramTimeline` component for kind pages |

## 5. Acceptance criteria

- **A-H02-1** Crash at every step boundary (and inside a step) of a 5-step test program: each external effect happens
  exactly once (counted on the fake), and the program ends `succeeded`.
- **A-H02-2** Two workers never run the same program concurrently (lease test with a barrier; a known-good control
  disables the lease and observes the double run).
- **A-H02-3** Cancel at every step runs compensation and ends `canceled`; undeclared semaphore names are refused.
- **A-H02-4** Exclusivity groups: queue, supersede and refuse behave as decision 7 (property test with random
  arrivals).
- **A-H02-5** Retries back off as decision 8; `Permanent` fails immediately; `NeedsHuman` waits and resumes on `wake`.
- **A-H02-6** Soft and hard deadlines fire once each under the fake clock.
- **A-H02-7** Events carry only allow-listed fields (a planted state field proves the filter).
- **A-H02-8** 10,000 waiting programs add < 5 ms p99 to job claiming on the seeded corpus (constitution V).
- **A-H02-9** The program timeline renders live; cancel from the console, CLI, REST and MCP reach the same action.
- **A-H02-10** No route outside the declared read-only list calls a provider, target or agent fake (every route
  enumerated; a known-good control route that calls the fake directly is detected).
- **A-H02-11** A program waiting for a `MaintenanceWindow` resumes at the window's next opening and not before (fake
  clock across a week wrap); a step whose budget does not fit the remaining window waits for the next one; `wake`
  skips the wait and writes an audit row; window time does not count toward deadlines.
- **A-H02-12** A signal sent while a step is running is applied exactly once at the next boundary (barrier test;
  control: decrementing the live count instead of the snapshot loses it).
- **A-H02-13** `Call` runs a sub-program on the same row and returns its outcome to `then`; a crash inside the callee
  resumes inside the callee (harness crash injection); no second row or lease is created.
- **A-H02-14** Wake-ups: a signalled program starts within 1 s p99 without polling (notification path), and within
  10 s when notifications are dropped (sweep path, fault-injected); a step over its budget is dropped without a
  commit; `program.overdue` is followed by exactly one `program.recovered`; the heartbeat program calls its URL once
  per minute while any worker runs (fake HTTP server).

## 6. Not in this spec

Any concrete program (each feature spec defines its own); migrating existing loops (decision 17); cross-region
workers (H35 decides whether a self-host can run several control-plane replicas — the lease design already allows
it); the `MaintenanceWindow` type (H01) and the window each subject stores (H10, H26, H28–H31); routing pages to
people (H17).

## 7. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H02-1 | A library crate (T2) or a plugin | A T2 crate: every hosting plugin needs it and plugins may not depend on each other (constitution I keeps the core small; this is part of "the job queue"). |
| Q-H02-2 | Lease length | 120 s with heartbeat every 30 s, the provisioner's leased-job values (so the code base has one lease pattern); step budget 5 minutes by default. |
| Q-H02-3 | Retention | 30 days ended, 90 days failed, 7 days events. |
| Q-H02-4 | Secrets in program state | None may be put in state (lint: state types cannot contain the `Secret` newtype); references only. |
| Q-H02-5 | "Run now" skipping a maintenance window | Allowed, through `wake`, for holders of the program's `wake` permission; audited with a reason. |
| Q-H02-6 | Dead-man heartbeat default | Off until `programs.heartbeat_url` is set. |

## 8. Constitution check

I (a T2 library extending the job queue the core already owns; definitions come from plugins) ✓ · III (state holds
references, never secret values) ✓ · IV (transitions through the outbox, allow-listed) ✓ · V (A-H02-8) ✓ · VII
(crash-injection tests with controls) ✓ · VIII (no new service: Postgres only) ✓ · IX (signals on four surfaces) ✓ ·
XII ✓.
