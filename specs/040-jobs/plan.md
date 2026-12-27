# Plan H19: jobs

Spec: [spec.md](spec.md). Constitution check: spec §9.

## 1. Data model (`p_jobs`, migrations owned by the `jobs` plugin)

```sql
-- Definitions live in the resource spec and its releases (H01); this table is the runtime view per job.
CREATE TABLE p_jobs.jobs (
  id TEXT PRIMARY KEY,                           -- job_<ulid>, stable across releases (resource_id + name)
  workspace_id TEXT NOT NULL, resource_id TEXT NOT NULL, name TEXT NOT NULL,
  scope TEXT NOT NULL DEFAULT 'resource' CHECK (scope IN ('resource','standalone','server-task','host-task')),
  server_id TEXT,                                -- server tasks
  schedule TEXT, timezone TEXT, release_id TEXT, -- mirrored from the current release for queries
  suspended BOOLEAN NOT NULL DEFAULT false, suspend_reason TEXT,
  consecutive_failures INT NOT NULL DEFAULT 0, failing_since TIMESTAMPTZ,
  last_run_id TEXT, next_occurrence TIMESTAMPTZ,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), updated_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ,
  UNIQUE (resource_id, name)
);
CREATE TABLE p_jobs.runs (
  id TEXT PRIMARY KEY,                           -- jrn_<ulid>
  job_id TEXT REFERENCES p_jobs.jobs(id),        -- NULL for ad-hoc one-off and system runs
  workspace_id TEXT NOT NULL, resource_id TEXT,
  kind TEXT NOT NULL CHECK (kind IN ('user','system')),
  trigger TEXT NOT NULL CHECK (trigger IN ('schedule','manual','api','deploy','system')),
  occurrence TIMESTAMPTZ, attempt INT NOT NULL DEFAULT 1, run_key TEXT NOT NULL UNIQUE,
  status TEXT NOT NULL CHECK (status IN ('pending','running','succeeded','failed','timed_out','canceled',
    'replaced','skipped','missed','unknown')),
  exit_code INT, reason TEXT, target_id TEXT, node_or_pod TEXT, release_id TEXT,
  tail TEXT,                                     -- last 20 lines, <= 4 KiB, redacted
  requested_by TEXT, program_id TEXT,
  started_at TIMESTAMPTZ, ended_at TIMESTAMPTZ, created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX runs_occurrence ON p_jobs.runs (job_id, occurrence, attempt) WHERE occurrence IS NOT NULL;
CREATE INDEX runs_job_time ON p_jobs.runs (job_id, created_at DESC);
CREATE TABLE p_jobs.host_task_flags (server_id TEXT PRIMARY KEY, enabled BOOLEAN NOT NULL DEFAULT false,
  run_as TEXT NOT NULL DEFAULT 'root', changed_by TEXT NOT NULL, changed_at TIMESTAMPTZ NOT NULL DEFAULT now());
```

`run_key` = SHA-256 of `job_id | occurrence | attempt` (or the one-off request's idempotency key), so a report
replayed after a reconnect updates the same row.

## 2. Contracts

- `crates/contracts/schedule`: `Cron::parse(&str) -> Result<Cron, CronError>` (problems name the field), `Cron::
  next_after(&self, t: OffsetDateTime, tz: &Tz) -> Option<OffsetDateTime>`, `occurrences(from, to)`, `key(job, t)`;
  `tests/vectors.jsonl` and `tests/vectors-full.jsonl` (made by `tools/schedule-vectors.mjs` and committed).
- `crates/contracts/deploy::workload`: `Job` (spec decision 3), `RunRequest`, `RunHandle { run_key, target_ref }`,
  `RunStatus`; `WorkloadTarget::{run, run_status, run_cancel, run_attach}` with `TargetError::Unsupported` defaults;
  capability keys `jobs_scheduled`, `jobs_one_off`, `jobs_exec_mode`.
- `crates/contracts/node-proto`: `apply.jobs[] { job_id, cron, timezone, suspended, template, limits, concurrency,
  deadlines, retries }`, commands `run.start { RunRequest, run_key }`, `run.cancel`, `run.attach` (opens H18's console
  rendezvous: the agent dials `/rt/console/{id}`; no PTY bytes on the link), events `job.run.started`, `job.run.ended`,
  `job.run.skipped`, `job.run.missed`.
- `crates/plugin-api`: `CronSchedule { kind, cron, timezone, payload }`, `fn cron_schedules(&self) ->
  Vec<CronSchedule>` on `Plugin` (default empty).

## 3. Agent (`crates/runner-agent`, module `jobs`)

- Scheduler task: one timer wheel over the node's jobs (next occurrence per job from the schedule contract);
  re-planned on every `apply`; fake clock in tests.
- Run supervisor: creates the container (labels, limits, env from the in-memory secret cache, mounts), enforces
  concurrency per job and `max_concurrent` per node, deadlines, retries, `replace` signals, `exec` mode through the
  engine's exec API; reports through the link or into a bounded on-disk buffer
  (`/var/lib/ever-one/job-reports.jsonl`, no variables, capped 1,000 entries / 7 days).
- Catch-up on start: compute occurrences since the last persisted `last_fired` per job; fire only the newest within
  `starting_deadline_s`; report the rest `missed`.
- Host tasks: a helper container (`privileged`, `pid: host`) running `nsenter -t 1 -m -u -i -n -p -- <argv>` as the
  configured user; only when the node's apply says `host_tasks: true`.

## 4. Programs (H02) and schedules

| Program / schedule | Steps |
|---|---|
| `jobs.run` | `authorize` (protected env → `jobs:run-protected`) → `start` (`WorkloadTarget::run`) → `wait` (status polling or events) → `collect` (exit code, tail) → `done`; `on_cancel` = `run_cancel` |
| `jobs.watch` (CronSchedule `* * * * *`) | expected occurrences per enabled job (paged, 1,000 jobs per pass) → compare with runs → `missed` / `unknown` → events |
| `jobs.prune` (daily) | retention per decision 22 |
| `jobs.sync` (reconcile helper per resource) | mirrors job rows from the current release; pushes suspend flags into the next `apply` |

`crates/server` gets a `cron_loop` beside `schedule_loop` in `worker.rs` that enqueues each plugin's
`CronSchedule` occurrences with `enqueue_job_once(dedupe = occurrence key)`.

## 5. Kubernetes and GitOps mapping (implemented in H07)

The render rules are spec decision 9; H19 contributes the golden fixtures (`crates/plugins/jobs/fixtures/k8s/*.json`)
and the `compute-conformance` scenarios `jobs.scheduled`, `jobs.concurrency`, `jobs.deadline`, `jobs.one_off`,
`jobs.exec`, which every adapter claiming the capabilities runs.

## 6. Frontend

`packages/plugins/jobs`: the resource Jobs tab (list with next occurrences in the job's and the viewer's time zone,
status of the last run, suspend toggle, run now), the run page (live logs through `logs`, exit code, timeline from
the program), the workspace Jobs page with filters, the "Run command" dialog (process, size, timeout, interactive →
opens H18's terminal), the server Tasks tab (built-in tasks and host tasks with the flag). Live via topic `jobs`.

## 7. Tests

Unit: schedule vectors, run-key stability, retention selection. Agent: fake-clock scheduler tests (concurrency,
catch-up, deadlines, retries, buffer overflow). Integration on real Postgres: `jobs.watch` missed detection,
`CronSchedule` once across two workers, permission matrix, planted-secret scan. Sandboxes: `compute-conformance` jobs
scenarios on `node-sandbox` (Docker, Podman) and `kube-sandbox`; host tasks on `node-sandbox` only.

## 8. Phases

1. `crates/contracts/schedule` with vectors; `CronSchedule` + `cron_loop`.
2. Contract additions (`Job`, `RunRequest`, `run*` verbs, node-proto), `jobs` plugin skeleton, one-off runs on nodes
   (`ever-one run`), system runs (unblocks H15 phase 2 and H10's release commands).
3. Scheduled jobs on nodes (agent scheduler, reports, buffer, catch-up), history, `jobs.watch`, events.
4. Kubernetes mapping goldens + conformance scenarios (with H07), GitOps refusal of imperative runs.
5. Exec mode, protected environments, interactive runs (H18), failure tracking and auto-suspend.
6. Server tasks (built-in maintenance, host tasks), console, docs `docs/platform/jobs.md` (new).
