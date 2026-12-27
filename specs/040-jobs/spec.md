# Spec H19: Jobs — scheduled and one-off commands in a resource's image and configuration

**Parents:** [H01](../022-resource-model/spec.md) decision 12 (`Workload.jobs[]`) and 15 (releases),
[H03](../024-compute-targets/spec.md) decisions 1 and 7 (the trait, the `jobs` capability),
[H04](../025-node-agent/spec.md) decision 12 (offline), [H05](../026-node-runtime/spec.md) decisions 6, 9, 11
(full-state apply, `restart: never`, security defaults), H07 (Kubernetes render and watch), H10 (release commands),
[H02](../023-durable-programs/spec.md); [target architecture](../hosting/01-target-architecture.md) §3 (kind `job`).

---

## 1. What this adds

| Piece | Where |
|---|---|
| **Jobs on resources**: cron jobs and one-off commands that run with a resource's release image and configuration | `Job` type in `crates/contracts/deploy::workload`; new plugin `crates/plugins/jobs` (schema `p_jobs`) |
| **Standalone `job` resources**: an image or source with no long-running process | kind `job`, registered by `jobs` |
| **The schedule contract**: one cron grammar, time zones, occurrence keys, used by One, the node agent and the Kubernetes mapping | new T1 crate `crates/contracts/schedule` (`ever-one-schedule-api`) |
| **Execution on targets**: the agent's local scheduler and run supervisor on nodes; CronJob/Job on Kubernetes | `crates/runner-agent` (`jobs` module), `node-proto` additions, `WorkloadTarget::run` |
| **Run history, logs, missed and failed detection, events** | `jobs` plugin |
| **System runs** that other specs use (H15 backups and test-restores, H10 release commands, H14 pre-checks) | the same `run` verb, `kind: system` |
| **Server tasks**: built-in node maintenance with history, and opt-in host tasks on the workspace's own nodes | `jobs` plugin + agent |

## 2. User scenarios

1. **A nightly job (P1).** On `web` a user adds job `report`, `0 2 * * *`, `Europe/Berlin`, command `bin/report
   --yesterday`. It runs in `web`'s release image with `web`'s variables on `web`'s node; the Jobs tab lists every run
   with status, exit code, duration and logs. *Test:* `node-sandbox` with the agent's fake clock: one run per
   occurrence, no duplicates.
2. **A one-off command (P1).** `ever-one run web -- ./manage.py migrate` starts a container from the current release,
   streams its output and exits with its code. *Test:* exit codes 0, 1, 137 propagate.
3. **Overlap (P1).** A 90 s job every minute: with `forbid` the overlapping occurrences are `skipped`; with `replace`
   the running one is stopped; with `allow` they overlap. *Test:* counts per policy on node and Kubernetes.
4. **One unreachable (P1).** The node loses its link for 10 minutes; jobs keep firing; the reports arrive on
   reconnect, none twice. *Test:* link cut in the sandbox.
5. **The server was off (P1).** Occurrences beyond the starting deadline are `missed` (with an event); after boot one
   occurrence still within its deadline runs once. *Test:* fake clock + agent restart.
6. **A failing job alerts and stops (P1).** Exit 1 three times: `job.failed` per run; with
   `max_consecutive_failures: 3` the job is disabled with a reason (`job.disabled`); the next success after resume
   emits `job.recovered`.
7. **On Kubernetes (P2).** The same job is a CronJob with the time zone, concurrency policy and deadlines; "Run now"
   creates a Job from its template. *Test:* `kube-sandbox` (golden objects + a run).
8. **Server maintenance (P2).** A server's Tasks tab shows `engine.prune` daily with history; "Run now" works; a
   failure notifies. *Test:* sandbox.
9. **A host task on an own server (P2).** An admin turns on host tasks for BYO node `lab-1` and schedules
   `apt-get autoclean` weekly; the same on an Ever-managed node is refused. *Test:* placement matrix.
10. **Interactive in production (P2).** `ever-one run web -it -- bash` in `production` by a member is refused (403);
    by an admin it opens and is audited, and recorded when the environment's H18 recording policy is on (off by
    default, Q-H18-2). *Test:* permission matrix.

## 3. Decisions

### 3.1 Ownership and model

1. **The `jobs` plugin owns** runtime job state (suspension, failure counters), run history, the standalone `job`
   kind, one-off runs, server tasks, missed and failed detection, and job events. **Job definitions attached to a
   resource are part of that resource's spec**, hence of its release (H01 decision 15): a job runs its release's image
   digest and configuration; editing a job makes a new release (no rebuild). Suspend, resume and "run now" are
   runtime operations, not releases.
2. **Four kinds of job:** (a) **attached** — in `app`, `stack` and `service` resources, with a template process
   (`process: web`) whose image, variables, secrets, mounts, network, user and limits it inherits, overridable
   per job; (b) **standalone** — a `job` resource with its own image or build source (H08, H11) and variables, no
   long-running process; (c) **system** — runs started by other specs, hidden from user job lists, permission
   checked by the caller; (d) **server tasks** (§3.7).
3. **The `Job` type** (fills H01's `Workload.jobs[]`): `name` (`^[a-z][a-z0-9-]{0,40}$`), `process` or `image`,
   `command[]` or `shell { interpreter: sh|bash, script ≤ 16 KiB }` (for images without an exec-form entry point),
   `args[]`, `env_overrides[]`, `mounts` (a subset of the process's; default all), `schedule { cron, timezone }`
   (absent = on demand only), `concurrency` (`forbid` default, `allow`, `replace`), `starting_deadline_s` (300),
   `active_deadline_s` (3600, max 86,400), `retries` (0, max 10), `backoff { base_s: 10, max_s: 600 }`, `resources`
   (default the process's), `mode` (`container` default, `exec`), `keep { runs: 100, days: 30 }`,
   `max_consecutive_failures` (0 = never suspend), `notify_on_success` (false). At most 50 jobs per resource.

### 3.2 Schedules

4. **Grammar:** five fields (minute, hour, day of month, month, day of week) with ranges, lists, steps and names, and
   the macros `@yearly`, `@monthly`, `@weekly`, `@daily`, `@hourly`. No seconds field, no `@reboot`, no `L`, `W` or
   `#`: the Kubernetes CronJob controller has none of them, and a job must mean the same on every target. When both day
   fields are restricted either may match (classic cron). Minimum interval: one minute. Time zone: IANA; UTC when the
   job names none. When the clock changes, a schedule with a fixed hour and minute fires once on each day it names: a
   time the clock skips fires at the first instant after the skip, a time that occurs twice fires on its first pass
   only. Every other schedule is an interval and follows real time (Q-H61-8 in
   [H61](../082-operations-workflows/spec.md)). On a Kubernetes target the CronJob controller evaluates the schedule
   itself and decides these two days its own way.
5. **`crates/contracts/schedule`** (T1, so the agent (T2) and plugins (T4) share it): parse, `next_after`,
   `occurrences(from, to)`, occurrence key `<job id>:<RFC 3339 UTC>`. It depends on `chrono` and `chrono-tz`
   (MIT/Apache-2.0) only. **Conformance:** a committed vector file made by `tools/schedule-vectors.mjs`, a second
   reading of the same rules that shares no code with the crate (2,000 expressions × 12 time zones, including the days
   the clock changes); the evaluator must match every vector.
6. **Plugins get cron too:** `crates/plugin-api` adds `CronSchedule { kind, cron, timezone, payload }` beside the
   existing interval `Schedule` (unchanged), enqueued with `enqueue_job_once(dedupe = occurrence key)` so two workers
   never fire one occurrence. H15's backup tick and the maintenance tasks below use it.

### 3.3 Where schedules run

7. **On the target, not in One.** A schedule fires where the work runs, so it keeps firing while One or the link is
   down (H04 decision 12), and on Kubernetes it is a native CronJob. One records, compares and alerts. (Backups are
   the exception: they need One's presigned URLs and verification, H15 decision 24.)
8. **Nodes:** H05's full-state `apply` gains `jobs[]` (with suspension flags); the agent's `jobs` module evaluates
   them with `crates/contracts/schedule` and starts each run as a container with `restart: never`, labels
   `ever.job`, `ever.run`, `ever.occurrence`, the H05 security defaults, variables resolved just in time and held in
   memory, and logs shipped with `source: job` and the run id. Reports are `event` frames `job.run.started` and
   `job.run.ended` (run key, occurrence, release, attempt, exit code, reason `completed|failed|oom|timeout|replaced|
   killed|start_error`), buffered offline up to 1,000 reports or 7 days. After agent or host downtime, each job runs
   at most its latest occurrence still within `starting_deadline_s`; the others are reported `missed`. In a node pool
   a job has one home node chosen by H26's scheduler, which moves it on node loss.
9. **Kubernetes** (H07 renders and watches; this is the mapping it must implement): scheduled jobs → `CronJob`
   (`schedule`, `timeZone`, `concurrencyPolicy` Forbid/Allow/Replace, `startingDeadlineSeconds`, `suspend`,
   `successfulJobsHistoryLimit: 3`, `failedJobsHistoryLimit: 3`; Job `backoffLimit` = `retries`,
   `activeDeadlineSeconds`, `ttlSecondsAfterFinished: 86400` (H07 decision 21's one day); pod `restartPolicy: Never`;
   labels `one.ever.co/job`, `one.ever.co/release`, H07 decision 24's set); manual and one-off runs → a `Job` from
   the same template with `one.ever.co/run-id`. H07's watch
   turns Jobs and Pods into the same run reports. GitOps targets carry the CronJobs in the render; imperative runs are
   refused there unless the target also has apply credentials.
10. **Capabilities** (H03 decision 7): beside `jobs`, H19 adds `jobs_scheduled`, `jobs_one_off`, `jobs_exec_mode`.
    `zero-runtime` and `vm-host` targets report false; a job on a target without the capability is refused at
    placement.

### 3.4 Run semantics

11. **Concurrency:** `forbid` — an occurrence while a run is active is recorded `skipped`; `allow`; `replace` — the
    active run gets SIGTERM, the process's grace (default 30 s), then SIGKILL, recorded `replaced`.
12. **Starting deadline:** an occurrence that cannot start within `starting_deadline_s` (node full, slow pull, node
    down) is `missed`.
13. **Timeout:** at `active_deadline_s`, SIGTERM, grace, SIGKILL; status `timed_out`.
14. **Retries:** up to `retries` further attempts with back-off `base × 2^n` capped at `max_s`; each attempt is a run
    row under the same occurrence.
15. **Per-node cap:** at most `jobs.max_concurrent` runs per node (default 4); further runs wait in the agent until
    their starting deadline. Job limits count against the node's capacity (H26 scheduler).
16. **Mode `exec`:** the command runs inside a ready replica of the template process (engine exec on nodes, pod exec
    on Kubernetes), sharing its filesystem and memory, for tasks that need the live container's state; refused when no
    replica is ready.
17. **Releases:** a new release updates a job from its next occurrence; a run in progress finishes on its old digest.

### 3.5 One-off runs and system runs

18. **`WorkloadTarget` gains** `run(cx, target, subject, RunRequest, key) → RunHandle`, `run_status`, `run_cancel`
    and `run_attach` (interactive, over H18's console channel), with an `Unsupported` default (H03 decision 1).
    `RunRequest { kind: user|system, template: process | image, command, env (values and references), mounts,
    network: environment|none, resources, active_deadline_s, labels, interactive, stdin }`. `stdin` carries data the
    caller must not put in argv or the environment listing (H15 passes its presigned URLs this way). Only `system`
    runs may also mount the agent's `/var/lib/ever-one/bin` read-only and a per-run `ever-scratch` directory.
19. **`ever-one run <resource> [--process p] [--cpu …] [--memory …] [--timeout …] [-it] [--detach] -- <cmd…>`** uses
    the environment's current release, prints output live, and exits with the command's code; `--detach` prints the
    run id. Runs are programs (`jobs.run`, H02): `start` → `wait` → `collect` → `done`, cancelable.
20. **Protected environments** (H01 decision 4; production by default): one-off runs need `jobs:run-protected`
    (admins by default; H23 refines); interactive ones go through H18's console relay (the agent dials the session)
    and are recorded only when the environment's recording policy is on (off by default, Q-H18-2). A one-off command
    sees the
    environment's secrets; the rule that production values never reach a Zero console (R80, R81) is kept, and hosted
    runs reach them only through this explicit, audited permission (Q-H19-3).
21. **Release commands** (pre/post deploy, the migration job that runs before new replicas) belong
    to H10, which runs them as system runs of this primitive (`trigger: deploy`).

### 3.6 History, logs, detection, events

22. **Runs** (`p_jobs.runs`, id `jrn_…`): job, occurrence, attempt, trigger (`schedule|manual|api|deploy|system`),
    status (`pending|running|succeeded|failed|timed_out|canceled|replaced|skipped|missed|unknown`), exit code, reason,
    target, node or pod, release, start, end, duration, and the last 20 log lines (≤ 4 KiB, redacted by the logs
    pipeline). Retention: the last 100 runs or 30 days per job, whichever keeps more; failed runs 90 days. Full logs:
    the `logs` plugin (`source: job`, `run_id`; its 14-day retention and R79 residency).
23. **Detection** (`jobs.watch`, every minute, the H02 reconcile helper): expected occurrences versus reported runs;
    no report `starting_deadline_s + 120 s` after an occurrence while the target is healthy → `missed` and an event;
    an unreachable target → `unknown` until its buffered reports arrive, then reconciled.
24. **Failure tracking:** `consecutive_failures` and `failing_since` per job; `max_consecutive_failures` > 0
    suspends the job with reason `auto_disabled`; the first success after failures emits `job.recovered`.
25. **Events** (H17's `jobs` category; H36 exposes them as webhooks): `job.failed` (status `failed` or `timed_out`),
    `job.recovered`, `job.disabled` (auto-suspension), `job.succeeded` (opt-in per job); added by this spec:
    `job.missed`. Fields: job, resource, run, occurrence, status, exit code; never variables or output beyond the
    redacted tail. (`job.run.started` / `job.run.ended` are agent frames, not user events.)

### 3.7 Server tasks

26. **Built-in maintenance tasks** per server, each with an editable schedule, history, "run now" and failure events:
    `engine.prune` (daily 03:30 server time, plus H05 decision 20's 80 % disk trigger; keeps the current and
    previous-two release images), `engine.build_cache_prune` (builder nodes, H11), `os.updates_check` (weekly; lists
    pending security updates; applying them is H30's policy), and links to the server's backup schedules (H15).
27. **Host tasks** (a script or argv run on the host, outside containers) exist **only on the workspace's own nodes,
    only when the server's `host_tasks` flag is on** (default off; set by a workspace admin, audited) and need
    `jobs:host-tasks`; they are refused on platform targets. The agent runs them in a short-lived privileged helper
    container that enters the host's namespaces (`nsenter -t 1 -m -u -i -n -p`) as `root` or a configured user, with
    the timeout, concurrency, history and event rules of every job; scripts ≤ 64 KiB.

### 3.8 Surfaces (constitution IX)

28. **Actions** (`jobs.*`): `create`, `update`, `delete`, `suspend`, `resume`, `trigger`, `run`, `cancel`, `runs.list`,
    `runs.get`, `logs`, `server_tasks.list|create|update|delete|trigger`. REST: `/v1/jobs`, `/v1/jobs/{id}`,
    `/v1/jobs/{id}/runs`, `/v1/jobs/{id}/trigger`, `/v1/jobs/runs/{run}`, `/v1/jobs/runs/{run}/cancel`,
    `/v1/jobs/resources/{id}/run`, `/v1/jobs/servers/{id}/tasks`. Topic `jobs` with `job_id, run_id, status, occurrence,
    exit_code, started_at, ended_at`.
29. **Permissions:** `jobs:read`, `jobs:write`, `jobs:run`, `jobs:run-protected`, `jobs:host-tasks`.
30. **Console:** a Jobs tab per resource (jobs, next five occurrences in the job's and the viewer's time zone, history,
    live logs, run now, suspend), a workspace Jobs page (every job; filters failing, suspended, missed), a "Run
    command" dialog, and a Tasks tab on each server.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/schedule` | T1 | new: grammar, evaluator, occurrence keys, vector conformance |
| `crates/contracts/deploy` | T1 | `workload::Job`, `RunRequest`, `RunHandle`; `WorkloadTarget::run*` with `Unsupported` defaults; capabilities |
| `crates/contracts/node-proto` | T1 | `apply.jobs[]`, commands `run.start|cancel|attach`, events `job.run.started|ended` |
| `crates/plugin-api` | T1 | `CronSchedule` beside `Schedule` |
| `crates/plugins/jobs` | T4 | new: `p_jobs`, kind `job`, programs `jobs.run`, `jobs.watch`, actions, HTTP, topic, server tasks |
| `crates/plugins/target-node` | T4 | `run*` verbs; jobs in the node desired state |
| `crates/runner-agent` (agent) | T2 | `jobs` module: scheduler, run supervisor, report buffer, host-task helper |
| `crates/server` | T5 | `cron_loop` for `CronSchedule`; `ever-one run`, `ever-one jobs …` |
| `packages/plugins/jobs` | — | Jobs tab, Jobs page, Run command dialog, server Tasks tab |

## 5. CLI

`ever-one jobs list [--resource r] [--failing]`, `ever-one jobs add <resource> <name> --cron "0 2 * * *" --tz
Europe/Berlin -- <cmd…>`, `ever-one jobs get|update|delete|suspend|resume <job>`, `ever-one jobs trigger <job>`,
`ever-one jobs runs <job>`, `ever-one jobs logs <run> [-f]`, `ever-one jobs cancel <run>`, `ever-one run <resource>
[-it] [--detach] -- <cmd…>`, `ever-one servers tasks list|set|trigger <server> [<task>]`.

## 6. Acceptance criteria

- **A-H19-1** The evaluator matches every committed vector (2,000 expressions × 12 time zones with DST); control: a
  build with a deliberately wrong DST rule fails the suite.
- **A-H19-2** A one-minute job on `node-sandbox` produces exactly one run per occurrence over 10 minutes; with the link
  cut for 10 minutes the runs continue and their reports arrive once each.
- **A-H19-3** `forbid`, `allow` and `replace` give the expected run, skip and replace counts on node and Kubernetes.
- **A-H19-4** Downtime: occurrences beyond the starting deadline are `missed` with an event; one within it runs once.
- **A-H19-5** Timeouts end `timed_out` with SIGTERM then SIGKILL; retries follow the back-off; a 137 exit is reported
  as `oom` when the engine says so.
- **A-H19-6** A new release changes a job's digest from the next occurrence; a running run keeps its digest.
- **A-H19-7** The CronJob and Job objects equal the goldens; "run now" on Kubernetes creates a Job from the template;
  GitOps targets refuse imperative runs.
- **A-H19-8** `ever-one run` uses the current release and its variables, streams output and returns the exit code;
  `--detach` and `cancel` work; interactive mode attaches through the console channel.
- **A-H19-9** Protected environments: a member without `jobs:run-protected` gets 403; an admin's run is audited; an
  interactive one is recorded only when the environment's recording policy is on (policy off as control: no
  recording is written).
- **A-H19-10** History retention (100 runs or 30 days, failed 90 days) under a fake clock; logs are queryable by run.
- **A-H19-11** Consecutive failures suspend the job at the threshold with `job.disabled`; `job.recovered` fires after
  the next success.
- **A-H19-12** Host tasks are refused on platform targets and on own nodes with the flag off; with it on they run
  with timeout and audit; control: a container job on the same node is unaffected by the flag.
- **A-H19-13** Built-in maintenance tasks show history, run on demand and emit failure events.
- **A-H19-14** No variable or secret value in run rows, events, program state or agent report buffers (planted-value
  scan with a known-bad control).
- **A-H19-15** The per-node cap holds (10 due runs, cap 4); the rest start within their deadline or are `missed`.
- **A-H19-16** Every action is on REST, CLI, MCP and console (surface-parity test); `CronSchedule` occurrences fire
  once across two workers.

## 7. Not in this spec

The timing and gating of release commands (H10); the terminal transport and session recording (H18); notification
channels (H17); the Kubernetes renderer and its watch (H07 implements decision 9); home-node placement in pools (H26);
OS update policy (H30); backup schedules (H15); long-running workers (processes, H05); job graphs and dependencies
between jobs (a later spec); event-triggered runs beyond the `trigger` API and deploy hooks (H36); CI runners (H33);
the platform's own upkeep (the existing `Schedule` and H02 programs).

## 8. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H19-1 | Where schedules fire | On the target (decision 7); One records and alerts. Backups fire from One (H15). |
| Q-H19-2 | Host tasks on own servers | Allowed, off by default per server, admin-only, audited; never on Ever-managed capacity. |
| Q-H19-3 | One-off commands in production, which see production secrets (rules R80 and R81 are about Zero consoles) | Allowed only with `jobs:run-protected` (admins), audited; interactive runs recorded only when the environment's H18 recording policy is on (off by default, Q-H18-2). |
| Q-H19-4 | Default concurrency policy | `forbid`. |
| Q-H19-5 | Limits on job count or frequency per plan | None beyond 50 jobs per resource and a one-minute minimum; time is billed as machine time (spec 013). |
| Q-H19-6 | Run history retention | 100 runs or 30 days, whichever keeps more; failed 90 days. |
| Q-H19-7 | Auto-suspend after failures | Off (`max_consecutive_failures: 0`); one setting per job. |
| Q-H19-8 | Seconds-level schedules and `L`/`W`/`#` | Not supported, to keep one behaviour on every target. |

## 9. Constitution check

I (a plugin; the schedule contract shared without plugin edges; targets implement `run` with a fake) ✓ · II (`croner`
MIT, `chrono-tz` MIT/Apache-2.0) ✓ · III (secrets by reference, resolved just in time; no values in history) ✓ · IV
(topic `jobs`, live run status and logs) ✓ · V (`jobs.watch` budgeted for 10,000 jobs on the seeded corpus) ✓ · VI ✓ ·
VII (A-H19-1…16 with controls) ✓ · VIII (no new service) ✓ · IX (decision 28) ✓ · XII ✓ · XIII (D-H0) ✓.
