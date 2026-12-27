# Plan H49: environments and release flows

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model

```sql
-- p_resources (H01's plugin; expand migrations owned by this spec's phases 1 and 2)
ALTER TABLE p_resources.environments ADD COLUMN IF NOT EXISTS parent_id TEXT, ADD COLUMN IF NOT EXISTS branch TEXT,
  ADD COLUMN IF NOT EXISTS expires_at TIMESTAMPTZ, ADD COLUMN IF NOT EXISTS purge_at TIMESTAMPTZ;   -- deleted_at exists
ALTER TABLE p_resources.resources ADD COLUMN IF NOT EXISTS parked_at TIMESTAMPTZ, ADD COLUMN IF NOT EXISTS purge_at TIMESTAMPTZ,
  ADD COLUMN IF NOT EXISTS keep_last_backup BOOLEAN NOT NULL DEFAULT false;
CREATE INDEX IF NOT EXISTS resources_purge ON p_resources.resources (purge_at) WHERE deleted_at IS NOT NULL;

-- p_envsync
CREATE TABLE p_envsync.settings (project_id TEXT, environment_id TEXT, workspace_id TEXT NOT NULL, settings JSONB NOT NULL,
  updated_by TEXT, PRIMARY KEY (project_id, environment_id));   -- sanitize{}, allow_from_protected, limits, branches[], merge
CREATE TABLE p_envsync.runs (                           -- esr_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT NOT NULL,
  source_environment_id TEXT NOT NULL, what TEXT NOT NULL CHECK (what IN ('config','data','both')),
  plan JSONB NOT NULL,                -- per resource: mode, estimate { bytes, seconds, cost }, sanitisers
  status TEXT NOT NULL CHECK (status IN ('planned','running','succeeded','failed','canceled')),
  steps JSONB NOT NULL DEFAULT '[]', change_set_id TEXT, program_id TEXT, started_by TEXT,
  started_at TIMESTAMPTZ, finished_at TIMESTAMPTZ, error JSONB);
CREATE TABLE p_envsync.lineage (resource_id TEXT NOT NULL, seq BIGINT GENERATED ALWAYS AS IDENTITY,
  source_resource_id TEXT, source_environment_id TEXT, mode TEXT NOT NULL, source_point JSONB,
  sanitizers JSONB NOT NULL DEFAULT '[]',               -- [{ kind, name, sha256, result }]
  run_id TEXT, synced_by TEXT, synced_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (resource_id, seq));

-- p_flows
CREATE TABLE p_flows.flows (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT, name TEXT NOT NULL,
  scope TEXT NOT NULL, current_version INT NOT NULL, status TEXT NOT NULL DEFAULT 'active',        -- active | paused
  saved_by TEXT NOT NULL, grants JSONB NOT NULL, deleted_at TIMESTAMPTZ);    -- unique (project_id, name) WHERE live
CREATE TABLE p_flows.versions (flow_id TEXT, version INT, doc JSONB NOT NULL, doc_hash TEXT NOT NULL,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (flow_id, version));   -- immutable (trigger)
CREATE TABLE p_flows.bindings (id TEXT PRIMARY KEY, flow_id TEXT NOT NULL, subject_kind TEXT NOT NULL, subject_id TEXT NOT NULL,
  on_trigger TEXT NOT NULL, enforce BOOLEAN NOT NULL DEFAULT false, UNIQUE (subject_kind, subject_id, on_trigger));
CREATE TABLE p_flows.runs (                             -- frn_…
  id TEXT PRIMARY KEY, flow_id TEXT NOT NULL, version INT NOT NULL, workspace_id TEXT NOT NULL, project_id TEXT,
  trigger JSONB NOT NULL, params JSONB NOT NULL, attempt INT NOT NULL DEFAULT 1, status TEXT NOT NULL,
  program_id TEXT, started_by TEXT, started_at TIMESTAMPTZ NOT NULL DEFAULT now(), finished_at TIMESTAMPTZ);
CREATE TABLE p_flows.steps (run_id TEXT, step_id TEXT, attempt INT, kind TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('pending','running','waiting','succeeded','failed','skipped','canceled')),
  input JSONB, outputs JSONB, handle JSONB, error JSONB, started_at TIMESTAMPTZ, finished_at TIMESTAMPTZ,
  PRIMARY KEY (run_id, step_id, attempt));
CREATE TABLE p_flows.hooks (id TEXT PRIMARY KEY, flow_id TEXT NOT NULL, token_hash BYTEA, secret_sealed BYTEA,
  allowed_params TEXT[] NOT NULL DEFAULT '{}', revoked_at TIMESTAMPTZ);                              -- fhk_…

-- p_gates
CREATE TABLE p_gates.settings (subject_kind TEXT, subject_id TEXT, workspace_id TEXT NOT NULL, settings JSONB NOT NULL,
  PRIMARY KEY (subject_kind, subject_id));              -- environment or resource: checks, external[], require_marker
CREATE TABLE p_gates.freezes (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, scope_kind TEXT NOT NULL, scope_id TEXT,
  starts_at TIMESTAMPTZ, ends_at TIMESTAMPTZ, windows JSONB, reason TEXT NOT NULL, on_freeze TEXT NOT NULL DEFAULT 'wait',
  created_by TEXT, deleted_at TIMESTAMPTZ);             -- frz_…
CREATE TABLE p_gates.waits (deployment_id TEXT PRIMARY KEY, resource_id TEXT NOT NULL, repo TEXT, sha TEXT,
  gate TEXT NOT NULL, detail JSONB NOT NULL, deadline TIMESTAMPTZ, next_poll_at TIMESTAMPTZ);        -- index (repo, sha)
CREATE TABLE p_gates.external_checks (id TEXT PRIMARY KEY, deployment_id TEXT NOT NULL, name TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'pending', url TEXT, reported_by TEXT, reported_at TIMESTAMPTZ, UNIQUE (deployment_id, name));

-- p_lifecycle
CREATE TABLE p_lifecycle.hooks (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL,
  environment_id TEXT, name TEXT NOT NULL, event TEXT NOT NULL, job JSONB NOT NULL, outputs JSONB NOT NULL DEFAULT '[]',
  on_failure TEXT NOT NULL DEFAULT 'fail', ord INT NOT NULL DEFAULT 0, enabled BOOLEAN NOT NULL DEFAULT true,
  deleted_at TIMESTAMPTZ);                              -- lch_…; unique (project_id, coalesce(environment_id,''), name)
CREATE TABLE p_lifecycle.runs (id TEXT PRIMARY KEY, hook_id TEXT NOT NULL, environment_id TEXT NOT NULL, ref_key TEXT,
  event TEXT NOT NULL, subject JSONB, attempt INT NOT NULL, status TEXT NOT NULL, run_key TEXT, output_names TEXT[],
  error JSONB, started_at TIMESTAMPTZ, finished_at TIMESTAMPTZ);                                     -- lcr_…

-- p_debugbox, p_updates
CREATE TABLE p_debugbox.instances (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, resource_id TEXT NOT NULL,
  environment_id TEXT NOT NULL, release_id TEXT NOT NULL, process TEXT, options JSONB NOT NULL, run_key TEXT,
  status TEXT NOT NULL, created_by TEXT NOT NULL, last_session_at TIMESTAMPTZ, expires_at TIMESTAMPTZ NOT NULL);
CREATE TABLE p_updates.updates (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, resource_id TEXT NOT NULL,
  from_tag TEXT, from_digest TEXT, to_tag TEXT, to_digest TEXT NOT NULL, level TEXT,
  status TEXT NOT NULL CHECK (status IN ('pending','scheduled','applying','applied','failed','skipped','held')),
  apply_after TIMESTAMPTZ, backup_id TEXT, deployment_id TEXT, error JSONB, UNIQUE (resource_id, to_digest));
CREATE TABLE p_updates.holds (resource_id TEXT, version TEXT, until TIMESTAMPTZ, reason TEXT, PRIMARY KEY (resource_id, version));

-- p_previews (H12's plugin): settings keys live in the existing JSONB; additive columns
ALTER TABLE p_previews.previews ADD COLUMN IF NOT EXISTS name TEXT, ADD COLUMN IF NOT EXISTS based_on TEXT,
  ADD COLUMN IF NOT EXISTS group_key TEXT, ADD COLUMN IF NOT EXISTS spent JSONB, ADD COLUMN IF NOT EXISTS keep_until TIMESTAMPTZ,
  ADD COLUMN IF NOT EXISTS withheld TEXT[];
CREATE TABLE p_previews.hooks (id TEXT PRIMARY KEY, project_id TEXT NOT NULL, token_hash BYTEA, secret_sealed BYTEA,
  allowed_variables TEXT[] NOT NULL DEFAULT '{}', revoked_at TIMESTAMPTZ);
```

Id prefixes are registered in `ObjectResolvers`. `p_deployments.deployments.status` gains `waiting_checks` (constraint only).

## 2. Contracts

- **`crates/contracts/envsync`** (T1): slot `DataCopies` of `DataCopier { kind, modes(&Spec) → &[Mode],
  estimate(cx, source) → Estimate, copy(cx, CopyRequest { source, into: New(env) | Beside(resource), mode, point })
  → Staged { handle, quarantined: true }, release(cx, staged) → ResourceId, replace(cx, target, staged), discard(cx,
  staged) }`; `SanitizerSpec` (`Sql { scripts, assert }`, `Job { run }`); `LineageEntry`. `copier-fake` records calls
  and can fail at each verb. Each real copier is a thin wrapper over its plugin's existing programs.
- **`crates/contracts/flows`** (T1): `FlowDoc`, `StepDoc`, `validate(doc, kinds) → Vec<Problem>` (cycles, unknown
  `needs`, kinds, expression references, depth), slot `StepKinds` of `StepKind { id, schema, permission(with) →
  (token, scope), plan(cx, with) → String, start(cx, StepCx, with) → StepHandle, poll(cx, handle) → Pending | Done {
  outputs } | Failed, cancel(cx, handle) }`; `step-fake`. Expressions reuse H09's parser with roots `params`, `steps`.
- **`crates/contracts/deploy`** (additive): `DeployHolds { evaluate(cx, &DeployContext) → GateAnswer }` with
  `GateAnswer::{Pass, Wait { reason, until, recheck_after }, Skip { reason }, Block(Problem)}` (several providers:
  the first non-`Pass` wins, `Block` over `Skip` over `Wait`); `DeployRouting { route(cx, &TriggerContext) →
  Pipeline | Flow(FlowStart) }`; `DeployHooks { before, after, failed → Vec<RunRequest> }`; `RunRequest { hold: bool,
  output_file: bool }`, `RunStatus { outputs: Option<Bytes> }` (≤ 64 KiB); `DeployOptions.skip_release_commands`.
- **`crates/contracts/vcs`**: `commit_checks(cx, repo, sha) → Vec<CheckState>`, `pull_request_for_commit(cx, repo,
  sha) → Option<PullRef>`; normalised event `vcs.checks { repo, sha }` → `source.checks_changed`.
- **`crates/contracts/resources`**: `KindRegistration { park: fn, unpark: fn }` (defaults: `stop` / `start` through
  `WorkloadTarget`); `Environment { parent_id, branch, expires_at }`.
- **Node protocol (H04, additive):** `run.start` carries `hold` and `output_file`; `job.run.ended` carries `outputs`
  (bytes, never logged); the agent ships `ever-hold` (a static binary, ~200 KiB) beside the backup helper.

## 3. Programs and consumers (H02)

| Name | Kind | Steps |
|---|---|---|
| `envsync.sync` | program per run (group `envsync:<source env>`, `Queue`) | `plan` (modes, estimates, limits, protected-parent rules) → per resource: `copy` (staged) → `sanitize` (scripts, assertions, jobs) → `release` or `hold dependents` + `replace` → `lineage`; config part: `ChangeSets::plan_set`; `on_fail`: `discard` staged copies |
| `envsync.on_branch` | consumer of `source.changed`, `source.ref_deleted`, `source.pull_request` (merged) | branch patterns → create environment; delete → grace; merge → `envsync.merge_up` |
| `envsync.merge_up` | program per merge | tree compare (H08) → per resource `promote` or leave to the push build → config change set on the parent → child `after_merge` |
| `envsync.expire` | schedule hourly | environments past `expires_at` or branch-delete grace → `environments.delete` |
| `flows.run` | program per run and attempt (lane `default`; group per flow by `concurrency`) | topological loop: ready steps → `StepKind::start` → `Wait` on handles (poll or signal) → record outputs → next; `on_fail` per step policy; `on_cancel` cancels handles |
| `flows.on_trigger` | consumers of `source.changed`, `deployment.succeeded`; cron schedules; hook route | match triggers → `flows.runs.start`; fills `DeployRouting` |
| `gates.recheck` | consumer of `source.checks_changed`; schedule 60 s over `p_gates.waits` due rows | signal the waiting pipeline's `admit` (semaphore `recheck`) |
| `lifecycle.run` | program per hook run | resolve image and variables → `WorkloadTarget::run` → wait → read outputs → write variables (H09) → record |
| `lifecycle.on_event` | consumer of `environment.*`, `preview.*`, resume and pause events | ordered hook runs per event; blocking events answer through a semaphore |
| `debugbox.instance` | program per instance | `approve` (protected) → `run` with `hold` → `ready` → `wait` (TTL, idle) → `run_cancel` → `deleted` |
| `updates.on_image` | consumer of `source.image_updated` | filter → upsert `updates` row → notify or schedule |
| `updates.apply` | program per update (group `resource-deploy` is H10's) | cooldown and window gate → backup proof → `DeployRequests` → watch → `applied` or `failed` (+ restore) |
| `resources.purge` | schedule 15 min over `purge_at` | hooks → export rule → destroy (kind program) → archive; environments after their resources |

## 4. Changes in other plugins

- **`deployments` (H10):** `admit` evaluates `DeployHolds` after `DeployGates` and loops on `Wait` (H02 `Wait` with
  semaphore `recheck` and the deadline); consumers call `DeployRouting` first; `pre_deploy` / `post_deploy` /
  `on_fail` append `DeployHooks` runs; the `source.image_updated` consumer returns early when the resource has a policy.
- **`previews` (H12):** trigger consumers (labels, comment verbs, tags, checks, cron, hook route), `name` resolution
  before `ref_key`, stack and group resolution in `previews.reconcile`'s `gate` step, placement rules in `instances`,
  the cap in `previews.expire`, `databases` step through `DataCopies`, schedule write through `Scaling`.
- **`resources` (H01):** delete → `park` program and `purge_at`; restore → `unpark`; environment delete and restore
  fan out over resources in `depends_on` order. **Data plugins:** `DataCopier` wrappers (`databases`: backup, fork,
  shared, empty; `volumes`: clone; `objects`: bucket copy; H44 stores: their preview hook) and `park` / `unpark`.

## 5. Frontend

`packages/plugins/envsync` (lineage card, create-from-parent dialog with the plan and estimates, sync dialog,
sanitiser editor); `flows` (list, form editor with a live graph, run view, templates); `gates` (Gates card, freezes
calendar, the waiting panel on a deployment); `lifecycle` (hooks, runs, outputs); `debugbox` (Debug button, instance
chip); `updates` (Updates tab); `resources` gains Trash; `previews` gains the new settings and the chain view.

## 6. Tests

- **Unit:** graph validation and scheduling (property: every order respects `needs`; ≤ 5 parallel); expressions; gate
  answer merge; the checks matrix (table-driven); naming over 10,000 refs; update filters; the output-file parser.
- **Conformance:** `DataCopier` scenarios (stage unreachable, release, replace keeps old or new, discard leaves
  nothing) on `copier-fake` and PostgreSQL in `node-sandbox`; `commit_checks` on four hosts' fixtures; every `StepKind`.
- **Integration (real Postgres):** every scenario of spec §2; crash injection in `envsync.sync`, `flows.run`,
  `resources.purge`, `updates.apply`; planted personal rows and planted secrets (child data, lineage, outputs, logs);
  a pipeline phase trace with and without each slot provider (A-H49-1).
- **E2E:** scenario 1's path (a preview with yesterday's sanitised production data) on `node-sandbox`; the flow
  run view with axe and keyboard checks; debug instance under load (`ever-one loadtest`, zero requests reach it).

## 7. Phases

1. Contracts and slots; pipeline hooks in `deployments` with no provider (A-H49-1).
2. Soft delete: park, restore, purge, Trash (A-H49-18).
3. `envsync`: create from parent, modes, staging, sanitisers, protected rules, lineage (A-H49-2…5, 10).
4. Sync down, branch environments, merge-up, expiry (A-H49-6, 7).
5. Preview controls (A-H49-8, 9, 10).
6. `gates`: checks, markers, freezes, external checks, `explain` (A-H49-14, 15). 7. `lifecycle`: hooks, outputs, cleanup (A-H49-16).
8. `flows`: documents, engine, core step kinds, triggers, binding (A-H49-11, 13). 9. Other kinds, templates, retry, run view (A-H49-12).
10. `debugbox` (A-H49-17). 11. `updates` (A-H49-19). 12. Surfaces, sections, console, docs (A-H49-20).
