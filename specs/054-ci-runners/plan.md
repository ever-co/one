# Plan H33: CI runners

Spec: [spec.md](spec.md). Constitution check: spec §10. Needs H31 (VMs, pools, `Machines`, custom-image capture) and
H32 (egress NAT, firewalls); H34 for cache buckets (an operator S3 endpoint covers tests); H05 for the container
substrate.

## 1. Data model (`p_ci`)

```sql
CREATE TABLE p_ci.installations (id TEXT PRIMARY KEY, provider TEXT NOT NULL CHECK (provider IN ('github','gitlab')),
  external_id TEXT NOT NULL, account TEXT NOT NULL, account_kind TEXT NOT NULL,   -- org | user | project | group
  workspace_id TEXT, base_url TEXT, token_sealed TEXT,                          -- GitLab access token
  webhook_secret_sealed TEXT, runner_group TEXT, repos_mode TEXT NOT NULL DEFAULT 'selected',
  linked_by TEXT, linked_at TIMESTAMPTZ, suspended_at TIMESTAMPTZ, UNIQUE (provider, external_id));
CREATE TABLE p_ci.repos (installation_id TEXT, repo TEXT, external_id TEXT NOT NULL, enabled BOOLEAN NOT NULL,
  allow_public_forks BOOLEAN NOT NULL DEFAULT false, max_concurrent INT, cache_gib INT NOT NULL DEFAULT 10,
  default_branch TEXT, PRIMARY KEY (installation_id, repo));
CREATE TABLE p_ci.classes (id TEXT PRIMARY KEY, workspace_id TEXT,              -- NULL = built-in
  label TEXT NOT NULL, substrate TEXT NOT NULL CHECK (substrate IN ('vm','container')),
  location_id TEXT, target_id TEXT, family TEXT, vcpus INT NOT NULL, disk_gib INT NOT NULL, image JSONB NOT NULL,
  docker TEXT NOT NULL, max_concurrent INT, hold_on_failure_min INT NOT NULL DEFAULT 0,
  max_job_hours INT NOT NULL DEFAULT 6 CHECK (max_job_hours BETWEEN 1 AND 24));
CREATE UNIQUE INDEX classes_label ON p_ci.classes (coalesce(workspace_id, '~builtin'), label);
CREATE TABLE p_ci.jobs (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, installation_id TEXT NOT NULL,
  repo TEXT NOT NULL, external_job_id TEXT NOT NULL, run_id TEXT, workflow TEXT, ref TEXT, head_sha TEXT,
  is_fork BOOLEAN NOT NULL, labels TEXT[] NOT NULL, class_id TEXT NOT NULL, vcpus INT NOT NULL,
  state TEXT NOT NULL, state_reason TEXT, machine_id TEXT, runner_name TEXT,
  queued_at TIMESTAMPTZ NOT NULL, admitted_at TIMESTAMPTZ, started_at TIMESTAMPTZ, completed_at TIMESTAMPTZ,
  conclusion TEXT, billed_minutes INT, UNIQUE (installation_id, external_job_id));
CREATE INDEX jobs_waiting ON p_ci.jobs (workspace_id, queued_at) WHERE state IN ('queued','waiting');
CREATE TABLE p_ci.machines (id TEXT PRIMARY KEY, job_id TEXT, class_id TEXT NOT NULL, substrate TEXT NOT NULL,
  substrate_ref TEXT NOT NULL,                                                  -- vm resource id or workload id
  runtime_token_sha256 TEXT NOT NULL, credential_sealed TEXT,                   -- JIT config / GitLab token until delivered
  delivered_at TIMESTAMPTZ, external_runner_id TEXT, state TEXT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), hold_until TIMESTAMPTZ, destroyed_at TIMESTAMPTZ);
CREATE TABLE p_ci.cache_entries (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, repo TEXT NOT NULL,
  scope_ref TEXT NOT NULL, key TEXT NOT NULL, version TEXT NOT NULL, object_key TEXT NOT NULL, size_bytes BIGINT,
  state TEXT NOT NULL CHECK (state IN ('reserved','committed')), last_used_at TIMESTAMPTZ NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), UNIQUE (repo, scope_ref, key, version));
CREATE TABLE p_ci.deliveries (provider TEXT, delivery_id TEXT, event TEXT, received_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (provider, delivery_id));
```

`sealed_columns`: `installations.token_sealed`, `installations.webhook_secret_sealed`, `machines.credential_sealed`
(set to NULL on delivery, in the same transaction that sets `delivered_at`). Built-in classes are seeded rows.

## 2. Contracts (`crates/contracts/ci`)

- `CiProvider`: `id()`, `verify_webhook(headers, body) -> Result<Vec<JobEvent>>`, `runner_credential(job, class,
  name) -> Secret` (GitHub JIT config; GitLab runner token + runner id), `delete_runner(ref)`, `job_status(job)`,
  `missed_deliveries(since) -> Vec<DeliveryId>` + `redeliver(id)`, `cancel_hint(job)`; `JobEvent { action
  (queued|in_progress|completed|canceled), external_job_id, repo, ref, labels, is_fork, started_at, completed_at,
  conclusion }`.
- `RunnerSubstrate`: `id()` (`vm`, `container`, `fake`), `capabilities` (docker modes, arches, holds),
  `provision(class, boot: BootSpec { runtime_token, ci_boot_url }) -> MachineRef`, `status`, `destroy`,
  `console(ref)` (serial for VMs, exec for containers).
- `vm` substrate: implemented in `ci` over H31's `Machines` slot (`take` from the class pool, else `create`;
  `serves = (workspace, job)`, `bill_to = none`); `container` substrate: a one-process workload (restart `never`,
  privileged off, rootless Docker when `docker: rootless`) applied through H03's `WorkloadTargets` on the class's node
  target.
- `crates/github-app` (T2): `AppCredentials::from_env`, `app_jwt()` (RS256 via `crates/crypto`),
  `installation_token(installation, permissions, repos)` with caching until 5 minutes before expiry.

## 3. Programs and schedules (H02)

| Program | Steps |
|---|---|
| `ci.job` | `accept` → `admit` (waits on `wake`; woken by any job end in the workspace and by capacity events) → `machine` → `credential` → `assign` (waits for the machine's first poll, ≤ 3 min, else `replace`) → `wait_start` (≤ 10 min idle rule) → `wait_end` (≤ `max_job_hours`) → `hold?` → `teardown` → `bill`; `on_cancel`/`on_fail` → `teardown` |
| `ci.reconcile` | every 60 s: provider job states for non-terminal jobs; machines without a live job → destroy; queued jobs without a machine past admission → re-provision |
| `ci.redeliver` | every 5 min (GitHub): read the App's delivery log since the last pass, redeliver failed `workflow_job` deliveries once |
| `ci.pools` | every 5 min: per (location, class, image) EWMA of arrivals over 30 min → H31 pool `target` |
| `ci.cache.gc` | daily: evict entries unused for 7 days, then LRU per repository above its limit; delete objects |

Admission (`admit`) runs under a per-workspace advisory lock: sum of `vcpus` of jobs in
`provisioning|assigned|running` + this job ≤ limit and class/repo caps; when capacity is short, a global step picks
the next workspace round-robin by served vCPU.

## 4. The machine side (`ever-one ci-boot`)

- Started by cloud-init with `ONE_CI_RUNTIME_URL` and the runtime token; long-polls `GET /v1/ci/runtime/assignment`
  (60 s), then writes the runner's files, starts the runner as user `runner`, and on exit powers the machine off.
- **Cache endpoint** on `127.0.0.1:51123`: the runner's job-started hook (`ACTIONS_RUNNER_HOOK_JOB_STARTED`) writes the
  original results URL to a local file and appends the local endpoint as the job's results URL to `$GITHUB_ENV`;
  `ci-boot` answers the cache service's methods (`CreateCacheEntry`, `FinalizeCacheEntryUpload`,
  `GetCacheEntryDownloadURL`) by calling One's `/v1/ci/runtime/cache/{reserve,commit,lookup}` and proxies every other
  method to the original URL. The pinned runner version is verified against this flow by an acceptance workflow; a
  runner upgrade that breaks it fails image acceptance and never reaches `stable`.
- Upload/download URLs are presigned by One for the workspace's cache bucket (`crates/crypto::sigv4`, 32 MiB parts,
  1 h expiry); `lookup` applies the scope rules (own ref, then the default branch; exact key first, then restore-key
  prefixes, newest first).

## 5. Webhooks

- `/v1/hooks/ci-github`: HMAC (`hmac_sha256_verify`), insert into `p_ci.deliveries` (duplicate → 200 "duplicate"),
  parse `workflow_job` → `JobEvent`, start or signal `ci.job` in the same transaction; `installation*` events update
  `p_ci.installations` and `p_ci.repos`.
- `/v1/hooks/ci-gitlab/{binding}`: constant-time compare of `X-Gitlab-Token`; `object_kind = build` events with
  `build_status` `pending|running|success|failed|canceled`.

## 6. Frontend (`packages/plugins/ci`)

"CI runners" under workspace settings: installations (link button to the App install URL, repositories with
toggles and fork policy), GitLab bindings, classes (built-in and custom, with price per minute from the rate), a live
job list (topic `ci`) with cancel and console, and minutes by repository and workflow for the current period.

## 7. Tests

`ci-fake` emulates both providers (webhook emission, JIT and runner APIs, job states, the delivery log); the `vm`
substrate runs against H31's `vmhost-fake` in unit and integration tests and against `vmhost-sandbox` in the KVM tier;
the live tier (R144) runs a workflow on a `ever-co` test repository and a gitlab.com test project, skipped with a
notice without credentials.

## 8. Phases

1. Contracts, `crates/github-app` extraction (A-H33-13), `p_ci`, `ci-fake`.
2. GitHub provider, classes, `ci.job` on the fake substrate (A-H33-1, 2, 4).
3. `vm` substrate, `ci-boot`, runner images and acceptance (A-H33-8, 11).
4. Admission, fairness, pools, reconcile and redelivery (A-H33-3, 7).
5. Caches (A-H33-5).
6. GitLab provider (A-H33-6); container substrate (A-H33-10); fork policy and holds (A-H33-9).
7. Billing, gate, surfaces, console, docs (`docs/platform/ci-runners.md`) (A-H33-12, 14).
