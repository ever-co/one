# Plan H50: cloud resources and customer-cloud clusters

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model

```sql
-- p_iac (new). The `infra` spec itself lives in p_resources (schema infra.schema.json).
CREATE TABLE p_iac.stacks (
  resource_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT NOT NULL,
  engine TEXT NOT NULL, engine_version TEXT NOT NULL, backend TEXT NOT NULL CHECK (backend IN ('one','own')),
  status TEXT NOT NULL,   -- new|planning|waiting|applying|ready|failed|needs_attention|destroying|destroyed|retained
  state_serial BIGINT NOT NULL DEFAULT 0, state_lineage TEXT, last_run_id TEXT, last_applied_at TIMESTAMPTZ,
  drift_policy TEXT NOT NULL DEFAULT 'report', drift_status TEXT NOT NULL DEFAULT 'unknown', next_drift_at TIMESTAMPTZ
);
CREATE TABLE p_iac.runs (
  id TEXT PRIMARY KEY, resource_id TEXT NOT NULL, workspace_id TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('plan','apply','destroy','refresh','import','drift')),
  status TEXT NOT NULL,   -- queued|preparing|planning|policy_failed|no_changes|waiting|applying|applied|failed|
                          -- cancelled|stale|superseded
  program_id TEXT, change_set_id TEXT, module_pin JSONB NOT NULL,       -- commit or registry version, lock hash
  inputs_generation BIGINT NOT NULL, base_serial BIGINT NOT NULL, plan_hash TEXT, plan_key TEXT,   -- sealed plan file
  summary JSONB, counts JSONB, policy JSONB, estimate JSONB,            -- a summary over 1 MiB is stored beside the plan
  job_target TEXT, error TEXT, created_by TEXT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), started_at TIMESTAMPTZ, finished_at TIMESTAMPTZ
);
CREATE INDEX runs_stack ON p_iac.runs (resource_id, created_at DESC);
CREATE TABLE p_iac.state_versions (
  id TEXT PRIMARY KEY, resource_id TEXT NOT NULL, serial BIGINT NOT NULL, lineage TEXT NOT NULL, size_bytes BIGINT NOT NULL,
  sha256 TEXT NOT NULL, storage_key TEXT, sealed BYTEA,   -- `sealed` only when the installation has no storage provider
  run_id TEXT, daily BOOLEAN NOT NULL DEFAULT false, created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (resource_id, serial, sha256)
);
CREATE TABLE p_iac.locks (resource_id TEXT PRIMARY KEY, lock_id TEXT, run_id TEXT, info JSONB, heartbeat_at TIMESTAMPTZ);
CREATE TABLE p_iac.outputs (resource_id TEXT, name TEXT, sensitive BOOLEAN NOT NULL, value JSONB,  -- NULL when sensitive
  secret_ref JSONB, serial BIGINT NOT NULL, updated_at TIMESTAMPTZ NOT NULL, PRIMARY KEY (resource_id, name));
CREATE TABLE p_iac.inventory (resource_id TEXT, address TEXT, type TEXT NOT NULL, provider TEXT NOT NULL,
  provider_id TEXT, region TEXT, name TEXT, console_url TEXT, tags_ok BOOLEAN, drift TEXT, serial BIGINT NOT NULL,
  PRIMARY KEY (resource_id, address));
CREATE TABLE p_iac.drift_reports (id TEXT PRIMARY KEY, resource_id TEXT NOT NULL, run_id TEXT NOT NULL,
  changes JSONB NOT NULL, status TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now());  -- open|accepted|reverted
CREATE TABLE p_iac.policies (scope TEXT, scope_id TEXT, rules JSONB NOT NULL, updated_by TEXT, PRIMARY KEY (scope, scope_id));
CREATE TABLE p_iac.stateful_types (workspace_id TEXT DEFAULT '', provider TEXT, type_glob TEXT);   -- '' = shipped list

-- p_managed_k8s (H28's plugin) and p_compute (H27's accounts): expand migrations owned by this spec
ALTER TABLE p_managed_k8s.clusters
  ADD COLUMN IF NOT EXISTS control_plane TEXT NOT NULL DEFAULT 'self',     -- self | provider
  ADD COLUMN IF NOT EXISTS cp_provider TEXT, ADD COLUMN IF NOT EXISTS cp_ref JSONB, ADD COLUMN IF NOT EXISTS network JSONB,
  ADD COLUMN IF NOT EXISTS bootstrap_access TEXT, ADD COLUMN IF NOT EXISTS drift_policy TEXT NOT NULL DEFAULT 'adopt',
  ADD COLUMN IF NOT EXISTS drift JSONB, ADD COLUMN IF NOT EXISTS remediation JSONB;
ALTER TABLE p_managed_k8s.pools
  ADD COLUMN IF NOT EXISTS capacity TEXT NOT NULL DEFAULT 'on-demand', ADD COLUMN IF NOT EXISTS sizes JSONB,
  ADD COLUMN IF NOT EXISTS source JSONB, ADD COLUMN IF NOT EXISTS zones JSONB,
  ADD COLUMN IF NOT EXISTS system BOOLEAN NOT NULL DEFAULT false, ADD COLUMN IF NOT EXISTS executor TEXT NOT NULL DEFAULT 'one';
CREATE TABLE p_managed_k8s.inventory (cluster_id TEXT, provider_id TEXT, type TEXT NOT NULL, name TEXT, region TEXT,
  console_url TEXT, created_by TEXT NOT NULL, tags_ok BOOLEAN, seen_at TIMESTAMPTZ NOT NULL,   -- one | controller
  PRIMARY KEY (cluster_id, provider_id));
CREATE TABLE p_managed_k8s.machine_claims (server_id TEXT PRIMARY KEY, cluster_id TEXT NOT NULL, pool_id TEXT NOT NULL,
  status TEXT NOT NULL, claimed_at TIMESTAMPTZ NOT NULL);                 -- claimed|joining|ready|releasing
CREATE TABLE p_managed_k8s.remediations (id TEXT PRIMARY KEY, cluster_id TEXT NOT NULL, node TEXT NOT NULL,
  rung TEXT NOT NULL, attempt INT NOT NULL, outcome TEXT, started_at TIMESTAMPTZ NOT NULL, finished_at TIMESTAMPTZ);
CREATE TABLE p_managed_k8s.costs (cluster_id TEXT, day DATE, source TEXT, amount_minor BIGINT, currency TEXT,
  breakdown JSONB, PRIMARY KEY (cluster_id, day, source));                -- source: estimate | provider
ALTER TABLE p_compute.cloud_accounts
  ADD COLUMN IF NOT EXISTS permission_sets JSONB NOT NULL DEFAULT '[]',   -- [{set, version, verified_at, missing[]}]
  ADD COLUMN IF NOT EXISTS auth_mode TEXT NOT NULL DEFAULT 'stored';      -- federated | assumed | stored
```

## 2. Contracts

- **`crates/contracts/iac-engine`** (T1): `trait IacEngine { fn id(); fn versions(); fn capabilities(); fn job(&self,
  phase: Phase, cx: &StackContext) -> JobSpec; fn parse_event(&self, line) -> Option<RunEvent>; fn parse_plan(&self,
  json) -> Result<PlanSummary>; fn parse_state(&self, json) -> Result<StateView>; }`, `Phase::{Init, Validate, Plan {
  refresh_only, destroy }, Apply { plan_file }, Show, Import }`, `StateView { serial, lineage, outputs[],
  inventory[] }`, slot `IacEngines`. Pure (no I/O). `policy::evaluate(&PlanSummary, &Rules, &StatefulTypes) ->
  Verdict` and `diff::render(&PlanSummary)` live here too, engine-neutral.
- **`crates/iac-conformance`** (T6): the scenarios of A-H50-2 driven through `iacrun`; used by both engine plugins.
- **`crates/contracts/k8s-control-plane`** (T1): `trait ControlPlaneProvider` (spec decision 31) with `ClusterSpec`,
  `PoolSpec`, `Observed { cluster, pools[], owned[] }`, `AdminCredential { server, ca, token, expires_at }`; slot
  `ControlPlanes`; module `conformance` (create, idempotent re-create by tag, pool ensure and resize, upgrade,
  external mutation, delete owned only).
- **`crates/contracts/cloud`** (additive, each default `Unsupported` or unchanged behaviour): `Credentials::Federated {
  audience, role }`; `session(cx, role, ttl) -> SessionCredentials` (for run jobs and control-plane calls);
  `price_sku(query) -> Money`; `bootstrap_template(sets) -> Template`; `evaluate_permissions(sets) -> Report`.
- **`crates/contracts/resources`** (additive): `KindRegistration.outputs_dynamic: Option<fn(&Cx, ResourceId) ->
  Vec<OutputValue>>`; `KindRegistration.pre_delete: Option<fn(…) -> DeleteVerdict>` (default `Allow`).
- **`crates/contracts/deploy`** (additive): `RemediationPolicy`, `Rung`; `Placement.capacity: Option<Capacity>` (absent
  = unchanged behaviour, left out of the canonical JSON).
- **`crates/contracts/catalog`** (additive): `Template.type: Service | Cloud` (default `Service`), the cloud fields,
  input types `CloudAccount`, `CloudRegion`, `CloudSize`.
- **Uses:** `ChangeSets::plan_op|propose|redeem` (H52), `ActionApprovals` (H23), `ConfigResolver`, `SecretsBackend`
  (H09), `WorkloadTarget::run` (H19), `Storage`, `Spans`, `Quotas` (H24), `Jurisdictions::allow` (H56),
  `EgressPolicies` (H45), `IdentityTokens::mint` (H30). A missing slot narrows a feature: without `ChangeSets` every
  apply needs the explicit `iac.apply` action by a person with `iac:apply`.
- **The fake cloud:** `crates/provisioner-mocks` gains resource APIs `managed_db`, `bucket`, `queue`, `dns_zone` (tags,
  read-only and read-write tokens, scripted failures, external mutation) and doubles for the three managed-cluster
  APIs with a small permission evaluator (tag conditions, pass-role). `iac-fake` modules (`*.fake.json`) list
  resources and call those APIs through the runner, so the whole path runs without the real engine.

## 3. Programs and consumers (H02)

| Name | Kind | Steps |
|---|---|---|
| `iac.run` | program per run, group `iac:<resource>` | spec decision 6; `on_fail` releases the lock unless the engine may still hold cloud calls (then `needs_attention`) |
| `iac.on_resource` | consumer of `resources.changed` (kind `infra`) | a new generation → queue a `plan` run (supersede) |
| `iac.on_changeset` | consumer of `changesets.approved|rejected|expired|void` | signal the waiting run, or mark it `stale` |
| `iac.drift_tick` | schedule every 5 minutes | start `drift` runs whose `next_drift_at` passed (within `iac.concurrent_runs`) |
| `iac.state_gc` | schedule daily | retention of state versions, runs and plan files |
| `iac.env_delete` | child of the environment delete program (H01) | per stack: a `destroy` run, `block` or `retain` |
| `k8s.cloud_create` / `_update` / `_upgrade` / `_delete` | programs, group `cluster:<id>` | spec decisions 33, 36, 39 |
| `k8s.observe` | schedule every 5 minutes per provider cluster | `list_owned` and `get_*` → inventory, adoption or `drifted`, health input |
| `k8s.remediate` | program per cluster, one at a time | pick up to `max_concurrent` unhealthy nodes below the brake → next rung → wait → record |
| `k8s.claim` / `k8s.release` | programs per server | claim → H28 host steps → `ready`; release → `k8s.reset` → wipe check → free |
| `k8s.cost_daily` | schedule 02:00 UTC | estimate from inventory × `price_sku`; provider cost when `cost-read` is granted |
| `catalog.verify_cloud` | program per entry revision (live tier) | stages C3–C6 of spec decision 27 |

## 4. The run job

- **`ever-one iacrun`** (`crates/iac-runner`, T2; part of the `ever-one` binary) is the entry point of image
  `ever-one-iac:<engine version>` (built by the release pipeline: the static binary, the pinned engine binary, CA
  certificates, `git`). It receives `EVER_IAC_JOB` (a URL) and `EVER_IAC_TOKEN` (run-scoped, one phase).
- Flow: fetch the job document (`JobSpec`, module location, inputs, backend configuration pointing at One's state
  endpoint with the state token) → fetch the module (Git through a short-lived read token from H08, registry, or
  inline files) → write `ever_override.tf.json` (backend, default tags) and `ever.auto.tfvars.json` → run each argv,
  sending JSON lines to `POST /v1/iac/runs/{id}/events` (batched every second) → upload `plan.bin` (sealed by One on
  receipt), `plan.json`, `state-show.json` → exit with the engine's code.
- Signals: `SIGTERM` → interrupt the engine, wait the grace period (300 s), report `interrupted`; a second → kill.
- Credentials are environment variables set by `WorkloadTarget::run` from the lease; `iacrun` never writes them to
  disk and scrubs them from event lines (exact-match redaction, the agent's rule).
- **State endpoint** (`crates/plugins/iac`): `GET|POST /v1/iac/state/{resource}`, `POST …/lock`, `POST …/unlock` (the
  engine's HTTP backend takes custom methods and paths). Bearer = the state token (HMAC over run, phase and lock id,
  checked against the run's status). `POST` checks lineage and that the serial grows.
- **Agent changes:** none beyond H19's `run` with `network: isolated` and the interrupt grace. H07's in-cluster agent
  gains `kube.proxy` with impersonation, used by `ever-one k8s proxy` for provider clusters.

## 5. Frontend

`packages/plugins/iac`: resource tabs (Plan and runs with the diff viewer, Outputs, Inventory, Drift, State), policy
editor, run log stream on topic `iac:<workspace>`. `packages/plugins/catalog`: "Cloud resources" filter and the cloud
entry form (account, region and size pickers, estimate panel, preview mode). `packages/plugins/managed-k8s`: class
choice and bootstrap step in the wizard (copyable command, live verification), pools with capacity and autoscaling,
tabs Inventory, Drift, Health, Cost. `packages/plugins/compute`: permission sets, role diff and federation status.

## 6. Tests

- **Unit:** plan and state parsers on golden engine output for three engine minors; parser fuzz (no panic, bounded
  memory); policy matrix; masking; stale detection; state token scope; tag mapping per provider; the drift adoption
  classifier; the remediation ladder with its brake (property test over node-state sequences).
- **Integration on real Postgres** with `iac-fake`, the fake cloud, `changesets`, `secrets-ever`, `deploy-fake`: every
  scenario of spec §2; crash injection at each step of `iac.run`, `k8s.cloud_create` and `k8s.cloud_delete`; lock
  contention; retention; the environment delete matrix; planted-secret scans (A-H50-5).
- **Conformance:** `iac-conformance` on `iac-fake` (every change) and `iac-tofu` (nightly: the real engine with its
  built-in data resource for the lifecycle scenarios and an operated generic REST provider from the registry pointed at
  the fake cloud; we write no engine provider, because the plugin protocol file is MPL-2.0); `k8s-control-plane`
  conformance on `fake` and on the three doubles (every change).
- **Live tier** (skips without credentials): C5 plan-only for every entry nightly; C6 weekly; one cluster per
  provider weekly (create, pool resize, spot pool from zero, upgrade one minor, an external edit adopted, delete,
  orphan scan by tag = 0).
- **e2e (console):** catalog database → plan → approve → the output in a variable; the cluster wizard on the fake.
- **Load:** 200 stacks with daily drift on one worker: no run waits over an hour; a 32 MiB plan JSON parses in 2 s.

## 7. Phases

- **A. Runner core:** contracts, `iac`, `iac-fake`, the fake cloud, runs, One-held state, outputs, change sets (A-H50-1, 3–7).
- **B. The real engine and policy:** `iac-tofu`, the runner image, own backend, policy, estimates, drift, import,
  environment delete (A-H50-2, 7–11).
- **C. Catalog:** `type: cloud`, entries, `provides`, previews, curation stages (A-H50-12, 13).
- **D. Clusters:** permission sets, bootstrap, federation, `k8s-control-plane`, `eks`, `gke`, `aks`, pools, add-on
  profiles, the access proxy, observe and drift, cost (A-H50-14–19, 21).
- **E. Machines and extras:** machine claims, remediation, `k8s-cp-iac`, later `iac-crossplane` (A-H50-20, 22).
