# Plan H10: releases and deployments

Spec: [spec.md](spec.md). Constitution check: spec §9.

## 1. Data model (`p_deployments`, the existing plugin's schema; expand-only)

```sql
ALTER TABLE p_deployments.deployments
  ADD COLUMN IF NOT EXISTS resource_id TEXT,
  ADD COLUMN IF NOT EXISTS trigger TEXT,           -- push|tag|manual|api|hook|image|config|promote|rollback|auto-rollback|restart|preview|tenant
  ADD COLUMN IF NOT EXISTS trigger_detail JSONB,    -- {commit, message_head, author, ref, digest, hook_id, source_environment}
  ADD COLUMN IF NOT EXISTS parent_id TEXT,
  ADD COLUMN IF NOT EXISTS build_id TEXT,
  ADD COLUMN IF NOT EXISTS program_id TEXT,
  ADD COLUMN IF NOT EXISTS phases JSONB NOT NULL DEFAULT '[]',   -- [{label, started_at, ended_at, outcome}]
  ADD COLUMN IF NOT EXISTS reason TEXT,
  ADD COLUMN IF NOT EXISTS notes JSONB NOT NULL DEFAULT '[]';
CREATE INDEX IF NOT EXISTS deployments_resource ON p_deployments.deployments (resource_id, created_at DESC)
  WHERE resource_id IS NOT NULL;

CREATE TABLE p_deployments.release_pointers (
  resource_id TEXT PRIMARY KEY, release_id TEXT NOT NULL, deployment_id TEXT NOT NULL,
  previous_release_id TEXT, rolled_back BOOLEAN NOT NULL DEFAULT false, updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE p_deployments.hooks (
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, label TEXT NOT NULL,
  token_hash TEXT NOT NULL UNIQUE, secret_sealed TEXT NOT NULL, selector JSONB NOT NULL, allowed_params TEXT[] NOT NULL DEFAULT '{ref,commit,image}',
  created_by TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), last_used_at TIMESTAMPTZ, revoked_at TIMESTAMPTZ
);
CREATE TABLE p_deployments.hook_failures (addr_hash TEXT PRIMARY KEY, count INT NOT NULL, since TIMESTAMPTZ NOT NULL,
  blocked_until TIMESTAMPTZ);
CREATE TABLE p_deployments.approvals (
  deployment_id TEXT NOT NULL, account_id TEXT NOT NULL, decision TEXT NOT NULL CHECK (decision IN ('approve','reject')),
  comment TEXT, at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (deployment_id, account_id)
);
```

Environment settings (`deploy_windows`, `allowed_sources`, group concurrency) live on H01's environment row
(`p_resources.environments.settings JSONB`, an additive column, written through H01's update action). Retention schedule
`deployments.prune` (daily): delete workload deployment rows older than 365 days beyond the newest 100 per resource;
Zero rows keep their rules.

## 2. Contracts

- `crates/contracts/deploy`: `DeployTrigger` enum; `DeployRequest { resource, trigger, source: DeploySource
  (Head|Commit|Image|Upload|Release), actor, options: DeployOptions { force_rebuild, no_cache, outside_window,
  preview_ref, note } }`; `DeployRequests` slot (`request(&mut PgConnection, DeployRequest) -> DeploymentId`, so a
  caller enqueues in its own transaction like the outbox); `DeployApprovals` slot + `ApprovalQuery`,
  `ApprovalRequirement`; `RollbackPolicy` (for H03's `on_fail` hook).
- `crates/contracts/resources`: `schema/deploy.schema.json`: `auto`, `queue`, `cancel_building`,
  `release_commands[]`, `rollout { strategy, max_surge, max_unavailable, min_ready_seconds, timeout_seconds,
  verify_seconds, smoke[], auto_rollback }`, `config_change` (H09).
- Uses: `Releases` (H01), `ConfigResolver` (H09), `SourceResolver` (H08), `BuildPrograms` (H11: start/cancel/result of
  `builds.run`, `verify_signature`), `WorkloadTargets` (H03).

## 3. Programs (H02)

**`deployments.pipeline`** (group `resource-deploy`, `Queue`; declared semaphores `cancel`, `approve`, `reject`,
`wake`; soft deadline 30 min, hard 6 h):

| Label | Does | Next |
|---|---|---|
| `admit` | `DeployGates` (rollback/restart/stop bypass); deploy window (`Wait { until: window open }`); supersede older queued pipelines (`signal(cancel)` with reason `superseded`) | `source` |
| `source` | commit via `SourceResolver` (or given), digest for images, upload id | `build` or `release` |
| `build` | `start_child(builds.run)`; `WaitChildren`; outcome `skipped` ends the pipeline `skipped`; reuse → digests | `release` |
| `release` | `ConfigResolver::resolve` + `Releases::create` (immutable row) | `artefacts` |
| `artefacts` | signature check when the environment requires it | `approve` |
| `approve` | `DeployApprovals::requirement`; `Wait` on semaphores until count or timeout | `pre_deploy` |
| `pre_deploy` | children `deployments.release_command` (phase `pre`), sequentially | `rollout` |
| `rollout` | `start_child(deployments.rollout { release, approved: true, policy })` | `verify` |
| `verify` | loop `Wait { poll: 2 s }` over `observe` + smoke checks until `verify_seconds` | `post_deploy` or `on_fail` |
| `post_deploy` | children `deployments.release_command` (phase `post`) | `finish` |
| `finish` | pointer, terminal status, events, audit (user-initiated) | done |
| `on_fail` | auto rollback child pipeline (`trigger: auto-rollback`, starts at `rollout`) when policy allows | done |
| `on_cancel` | cancel build child; before rollout: end; during rollout/verify: rollback as `on_fail` | done |

**`deployments.release_command`**: `apply_job` (one-shot process with idempotency key) → `wait_exit` (poll
`observe`, back-off 2 s → 10 s, timeout) → `collect` (exit code, log tail ≤ 200 lines through `logs`) → `cleanup`
(`destroy` the job process) → outcome.

Consumers: `deployments.on_source` (`source.changed`, `source.image_updated`), `deployments.on_config`
(`config.drifted` via H09's call to `DeployRequests`; no separate consumer needed). Schedules: `deployments.prune`.

## 4. Smoke checks and probes

`probe.http { url (container address), method GET, timeout, expect }` added to `node-proto` and the agent
(the same code as `supervisor`'s HTTP probes, H05 decision 8). Public checks use `outbound::public` with a 10 s cap and
no redirects; results are stored in `phases[].outcome.smoke`.

## 5. Frontend (`packages/plugins/deployments`)

Deployment page: phase timeline (`ProgramTimeline`), live build log (H11 component), release-command logs, verify
result with smoke outcomes, approvals panel (approve/reject with comment), diff tab. History: filters, trigger icons,
"roll back to this". Promote dialog (shows the diff of digests and the target's config). Hooks page (create shows the
URL once, revoke, last used). All live on `deployments:<workspace>`.

## 6. Tests

Unit: queue policy (property, random arrivals), window computation (time zones, DST), diff (every field), hook
parameter validation. Integration (real Postgres, fake target, fake builder): every scenario of spec §2; crash
injection at each label; approvals with the slot fake; Zero e2e suite untouched (A-H10-1). Node sandbox (with H05):
a real migration command and a crash-after-switch image for the verify window.

## 7. Phases

1. Contracts (`DeployRequests`, `DeployApprovals`, schemas) + data + pipeline skeleton (admit → release → rollout →
   finish) on the fake target (A-H10-1, 2).
2. Triggers (consumers, manual/API, group deploy) + queue policy + windows (A-H10-7, 9).
3. Release commands (A-H10-3).
4. Verify window, smoke checks, automatic rollback (A-H10-4).
5. Manual rollback, promote, diff (A-H10-5, 6, 11).
6. Hooks, approvals, lifecycle actions (A-H10-8, 10).
7. Surfaces, console, docs (`docs/platform/deployments.md` updated) (A-H10-12).
