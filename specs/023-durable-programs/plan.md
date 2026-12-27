# Plan H02: durable programs

Spec: [spec.md](spec.md).

## 1. Tables (core migration set, `crates/programs/migrations`)

```sql
CREATE TABLE one_program (
  id TEXT PRIMARY KEY, kind TEXT NOT NULL, owner_plugin TEXT NOT NULL,
  subject TEXT, exclusive_group TEXT, workspace_id TEXT,
  label TEXT NOT NULL, state JSONB NOT NULL, outcome JSONB,
  frames JSONB NOT NULL DEFAULT '[]',       -- call stack of decision 6a: [{kind, label, state, attempts, then}]
  wait_reason TEXT,                         -- 'window' | 'children' | 'human' | 'poll' | '__queued'
  status TEXT NOT NULL CHECK (status IN ('running','waiting','succeeded','failed','canceled')),
  parent_id TEXT REFERENCES one_program(id),
  attempts INT NOT NULL DEFAULT 0, last_error TEXT,
  lease_owner TEXT, lease_until TIMESTAMPTZ, next_run_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  deadline_at TIMESTAMPTZ, hard_deadline_at TIMESTAMPTZ, overdue_sent BOOLEAN NOT NULL DEFAULT false,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  ended_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX one_program_exclusive ON one_program (subject, exclusive_group)
  WHERE status IN ('running','waiting') AND exclusive_group IS NOT NULL;
CREATE INDEX one_program_due ON one_program (next_run_at) WHERE status IN ('running','waiting');
CREATE TABLE one_program_semaphore (program_id TEXT REFERENCES one_program(id), name TEXT, count INT NOT NULL,
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (program_id, name));
CREATE TABLE one_program_event (id BIGSERIAL PRIMARY KEY, program_id TEXT, label TEXT, status TEXT, attempt INT,
  message TEXT, at TIMESTAMPTZ NOT NULL DEFAULT now());
```

Queued programs (exclusivity `Queue`) have status `waiting` with `label = '__queued'` and no unique-index entry
(their `exclusive_group` is set when they are promoted).

## 2. Engine

- `ProgramDefinition` trait (object-safe wrapper over the typed `Program` trait); registry keyed by `KIND`.
- `Engine::start(tx, kind, subject, state, opts) -> ProgramId` (inside the caller's transaction, like the outbox).
- Worker: a loop that (a) wakes on `NOTIFY one_program_wake`, on `one_job` kind `programs.run`, at the earliest
  `next_run_at` it knows, and on a 10 s sweep of `one_program_due` (spec decision 4a), (b) takes the lease with
  `UPDATE … SET lease_owner = $me, lease_until = now() + 120s WHERE id = $1 AND (lease_until IS NULL OR lease_until <
  now())`, (c) snapshots the semaphores and runs one step under `tokio::time::timeout(budget)` with no transaction
  open across the step's network calls (never hold a transaction across a network call: the step's own writes and
  the engine's transition commit together after the calls), (d) commits, decrementing only the snapshotted semaphores, (e) loops while `Next`.
- Heartbeat task per running step (every 30 s extends the lease; a failed heartbeat cancels the step future).
- `Call`/return: push/pop on `frames`; the top frame's kind dispatches the step; attempts are per frame.
- Window gate: `Wait { until: Window(w) }` sets `wait_reason = 'window'`, `next_run_at = w.next_open(now).start`; on
  resume `cx.window_left()` = end of the open interval − now; `wake` clears the wait and writes an audit row.
- Singleton `programs.heartbeat` started at boot by the plugin host (exclusivity `singleton`, `Refuse` duplicates);
  calls the URL through `crates/outbound` (public-address rule) with a 10 s timeout.
- `StepCx` offers: `tx()` for plugin writes, `idempotency_key()`, `signal()/take()`, `start_child()`,
  `children()`, `emit()`, `audit()`, `clock()`, `notify_owner()` (H17 when present; no-op otherwise).
- Typed errors: `StepError::{Transient, Permanent, NeedsHuman}`; `?` on provider errors maps through `From`.

## 3. Reconcile helper

`reconcile::spawn_for(subject, kind)` ensures one long-lived program per subject; a `generation` bump calls
`signal(checkup)`; the program's loop: read desired → ask target → apply diff (child programs for slow parts) →
wait (`Wait { until: now + interval }`).

## 4. Test harness

`ProgramHarness`: in-process engine on real Postgres, fake clock, `crash_at(label, phase)` injection
(before-effect, after-effect-before-commit, after-commit), effect counters, random-arrival generator for
exclusivity property tests.

## 5. Phases

1. Tables + engine + worker + harness; NOTIFY wake-ups, sweep, step budget (A-H02-1, 2, 5, 6, 14).
2. Semaphores (snapshot semantics), children, calls, exclusivity, compensation, window gate (A-H02-3, 4, 11, 12, 13).
3. HTTP/CLI/MCP + topic + console timeline; the route-enumeration test (A-H02-7, 9, 10).
4. Metrics + retention + heartbeat program + performance on the seeded corpus (A-H02-8, 14).
