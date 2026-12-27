# Plan H03: compute targets

Spec: [spec.md](spec.md).

## 1. Data

```sql
CREATE TABLE p_compute.targets (
  id TEXT PRIMARY KEY, workspace_id TEXT, kind TEXT NOT NULL
    CHECK (kind IN ('node','node-pool','kubernetes','gitops','zero-runtime','vm-host','fake')),
  name TEXT NOT NULL, labels JSONB NOT NULL DEFAULT '{}', config JSONB NOT NULL DEFAULT '{}',
  capabilities JSONB NOT NULL DEFAULT '{}', capacity JSONB NOT NULL DEFAULT '{}',
  health TEXT NOT NULL DEFAULT 'unknown', health_at TIMESTAMPTZ,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX targets_name ON p_compute.targets (coalesce(workspace_id,'~platform'), name) WHERE deleted_at IS NULL;
CREATE TABLE p_compute.target_offers (target_id TEXT REFERENCES p_compute.targets(id), plan TEXT, workspace_id TEXT,
  isolation_level TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  CHECK ((plan IS NULL) <> (workspace_id IS NULL)));
CREATE TABLE p_compute.placement_policies (workspace_id TEXT NOT NULL, version INT NOT NULL,
  allowed_target_kinds TEXT[], allowed_regions TEXT[], min_isolation TEXT, max_hourly_cost_micro_usd BIGINT,
  created_by TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (workspace_id, version));
-- additive, owned by H30: ALTER TABLE p_compute.targets ADD COLUMN trust_domain TEXT …
```

Backfill: `INSERT … SELECT` one `node` target per live server (`config = {"server_id": …}`), same name.
`servers.rs::create`/`remove` write the target in the same transaction.

## 2. Contract types (`crates/contracts/deploy::workload_target`)

`TargetKind`, `Capabilities` (closed struct, `deny_unknown_fields`), `Plan { processes: Vec<ProcessPlan>,
routes, volumes, warnings }`, `ProcessPlan { name, action: Create|UpdateInPlace|Replace|Delete|Noop, reasons }`,
`Observed`, `ProcessObserved`, `LogQuery`, `LogStream` (bounded `mpsc` wrapper, the realtime crate's pattern),
`ExecRequest`/`ExecSession`, `MetricsQuery`/`MetricSeries`, `ExportArtifacts`, `TargetError`, `IdempotencyKey`
(from H02). Registry `WorkloadTargets` keyed by `TargetKind`. Every trait method beyond the base set (spec 1a: `run*`,
`http_call`) has a default body returning `TargetError::Unsupported`; `Capabilities` is a closed struct whose later keys
(spec 7a) are `Option`/empty by default so older adapters serialise unchanged. Slot `TargetDirectory` (spec 7b) is
filled by `compute`.

## 3. The deploy program

`deployments.rollout` states: `resolve` → `plan` → `approve?` → `apply` → `wait_ready` (poll `observe` every 2 s,
back-off to 10 s) → `switch` (environment pointer, route switch via H06 when the target is node-based) → `report`
→ done; `on_fail` → H10's rollback policy hook (until H10: mark failed, keep the previous release serving).
Exclusivity `resource-lifecycle` with `Queue`; `cancel` is a declared semaphore whose compensation stops the new
replicas and leaves the previous release serving; resource deletion starts its destroy program with `Supersede`.

Placement validation order: caller rights → offer/scope → placement policy (spec 9a) → capabilities → constraints;
the first failing rule becomes the problem returned.

## 4. Fake and conformance

`deploy-fake` gains `WorkloadFake { profile: Normal|Slow|Flaky(p)|CrashMidApply|Partition(duration) }` with effect
counters. `compute-conformance` exposes `run_suite(adapter_factory, capabilities)`; each scenario is a `#[test]`
generated per adapter crate by a macro.

## 5. Frontend

`packages/plugins/compute`: a Targets page (tabs: Workspace, Offered), target detail (capabilities, health, labels,
what runs here), the placement picker component used by resource forms, the plan preview dialog.

## 6. Phases

1. Contract + fake + conformance skeleton; additive defaults (A-H03-5, 12).
2. Targets table, backfill, offers, service-workspace visibility, API under `/v1/compute/` (A-H03-2, 4, 11).
3. Placement validation + placement policies (A-H03-3, 9).
4. Rollout program (queue semantics) + plan dry run (A-H03-6, 7, 8, 10).
5. Console + docs (`docs/platform/compute.md` updated: targets).
