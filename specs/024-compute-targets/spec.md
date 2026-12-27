# Spec H03: Compute targets — the workload seam, the target registry, placement, conformance

**Parents:** [H01](../022-resource-model/spec.md) (resources, workloads, releases), [H02](../023-durable-programs/spec.md)
(programs), [target architecture](../hosting/01-target-architecture.md) §4.2.

---

## 1. What this adds

| Piece | Where |
|---|---|
| **The `WorkloadTarget` trait**: plan/apply/status/logs/exec/metrics/destroy/export for H01 workloads | `crates/contracts/deploy::workload_target` (next to `DeployTarget`, which is unchanged) |
| **The target registry**: target rows (kind, scope, owner, capabilities, health, labels) | new tables in the `compute` plugin (`p_compute.targets`), which owns servers |
| **Placement**: validating a resource's placement against a target's capabilities and the caller's rights | `compute` plugin, called by `resources` through the `Placement` slot in `crates/contracts/resources` |
| **The deploy program**: release → plan → apply → wait → report, built on H02 | `deployments` plugin (`deployments.rollout` program) |
| **`workload-fake`**: an in-memory target with fault injection | `crates/plugins/deploy-fake` (extended) |
| **`compute-conformance`**: one scenario suite for every adapter | new crate `crates/compute-conformance` |

## 2. User scenarios

1. **Listing where things can run (P1).** A workspace member opens "Targets" and sees the workspace's targets (its
   servers, attached clusters, connected clouds) and the platform targets offered to it (Ever-managed capacity,
   the Zero managed runtime), each with kind, health, capacity and capabilities. *Test:* API lists both scopes; a
   member of another workspace sees none of the first workspace's targets (404 on direct read).
2. **Placing a resource (P1).** A resource placed on a target that cannot satisfy it (a UDP port on a target
   without UDP; a volume on a target without volumes; an `arm64`-only image on an `x86_64` node) is refused with a
   problem naming the capability. *Test:* a capability matrix test.
3. **Deploying through the fake (P1).** A release deploys to `workload-fake`; the program plans a diff, applies it,
   waits for health, reports `running` and sets `observed_generation`. Injected faults (slow, flaky, crash,
   partition) end in `running` after retries or `failed` with a reason, never in a wrong state. *Test:* the
   conformance suite against the fake with each fault profile.
4. **Zero hosting keeps working (P1).** Zero deployments go through `DeployTarget` (`hosting`, `hosting-local`). *Test:*
   the existing hosting suite unchanged.

## 3. Decisions

### 3.1 The trait

1. **`WorkloadTarget`** (async, object-safe):
   - `fn kind(&self) -> TargetKind` and `fn capabilities(&self, target: &TargetRow) -> Capabilities`;
   - `async fn plan(&self, cx, target, desired: &Workload, observed: &Observed) -> Result<Plan, TargetError>` —
     pure with respect to the outside world (may read, never write);
   - `async fn apply(&self, cx, target, plan: &Plan, key: IdempotencyKey) -> Result<Applied, TargetError>` —
     idempotent by `key` (H02 decision 3);
   - `async fn observe(&self, cx, target, subject) -> Result<Observed, TargetError>` — per process: desired
     replicas, ready replicas, image digest running, restarts, last exit, conditions;
   - `async fn logs(&self, cx, target, subject, LogQuery) -> Result<LogStream, TargetError>` (bounded stream);
   - `async fn exec(&self, cx, target, subject, ExecRequest) -> Result<ExecSession, TargetError>` (console channel
     rules: ordered, lossless, bounded, never through the outbox);
   - `async fn metrics(&self, cx, target, subject, MetricsQuery) -> Result<MetricSeries, TargetError>`;
   - `async fn destroy(&self, cx, target, subject, key) -> Result<(), TargetError>`;
   - `async fn export(&self, cx, target, subject) -> Result<ExportArtifacts, TargetError>` (manifests, Compose
     file, volume archives, per constitution III).
   Methods a kind cannot support answer `TargetError::Unsupported` (the provisioner's `NotImplemented` pattern,
   spec 014 decision 9) and are listed false in `Capabilities`.
1a. **Additive members for other specs** (each with an `Unsupported` default, so an adapter that does not implement one
    still compiles and the conformance suite skips it by capability): `run`, `run_status`, `run_cancel`, `run_attach`
    (H19: one-off and scheduled runs; `run_attach` over H18's console relay); `http_call` (H21: runtime calls to a
    process's own address; H05 and H07 implement it); `ExecRequest.mode` (`exec|attach|debug|forward`) and
    `ExecRequest.rendezvous` (H18: the agent or pod dials the console session). Volume operations that are not desired
    state live in the separate `VolumeTarget` trait beside this one (H13: inspect, locate, snapshot, restore,
    `stream_out`/`stream_in`, rekey, delete; H15 adds `encrypt_to`, `upload` and `identity_ref` to the streams).
    Certificates delivered into a process (`deliver_to`, H14) travel in the edge state (H06), not in this trait.
2. **`Plan`** is data, serialisable, shown in the console before risky applies ("this will restart 3 processes and
   detach volume `data`"). Plans are per process: `create`, `update-in-place`, `replace` (rolling: H10 owns the
   rollout strategy object, H05 and H07 implement it per target), `delete`, `noop`.
3. **`TargetError`** is typed: `Transient` (retry), `Unreachable` (agent offline: wait, do not fail),
   `Capacity` (no room: the scheduler may re-place, H26), `Invalid` (permanent), `Unsupported`.

### 3.2 Targets

4. **`p_compute.targets (id tgt_…, workspace_id NULL for platform scope, kind, name, labels jsonb, config jsonb,
   capabilities jsonb, health (unknown|healthy|degraded|unreachable), capacity jsonb, created_by, created_at,
   deleted_at)`.** Kinds: `node` (one server; `config.server_id` → `p_compute.servers`), `node-pool` (H26),
   `kubernetes` (H07), `gitops` (H07), `zero-runtime` (wraps the `hosting` plugin; H21), `vm-host` (H31: one target per
   scope and location, covering every VM host there, so the allocator picks the host), `fake`.
5. **A server is a node target.** Every existing `p_compute.servers` row gets a `node` target in a backfill (expand
   migration); creating a server creates its target in the same transaction. Servers stay where they are; the
   target row is the scheduling-facing view.
6. **Scope:** workspace targets are BYO (the workspace's own servers, clusters, cloud accounts). Platform targets
   (`workspace_id IS NULL`) are Ever-managed capacity, offered to workspaces by a **target offer** rule
   (`p_compute.target_offers (target_id, plan or workspace, isolation_level)`); H30 defines isolation levels and
   H24 the prices. An offer to exactly one workspace is **dedicated capacity** (H30's trust domain
   `customer-dedicated`): the same placement path, with "dedicated" a property of the offer, not a new target kind.
6a. **Managed services are built from the same primitives** (the service-workspace pattern): the servers, pools and
    VMs behind platform targets, and the processes of managed services that run on them (managed databases, CI
    runners, load balancers), are ordinary rows of the **platform service workspace** (H27 decision 5,
    `ONE_PLATFORM_WORKSPACE`, staff only). The customer's project holds the logical resource and its meters; it sees
    the platform target and its own processes' status, never the service workspace's servers.
7. **Capabilities** are a closed set (the schema lists every key): `arch[]`, `protocols` (tcp/udp/http),
   `public_ingress`, `volumes` (none/local/network), `gpu`, `privileged_allowed`, `max_replicas`, `exec`, `logs`,
   `metrics`, `jobs`, `sandboxed_runtime`, `kubernetes_version`, `regions[]`. Adapters compute them from the
   target's facts (node heartbeat info, cluster discovery).
7a. **Keys added by later specs** (additive changes to the closed set; the schema lists each with its owner):
    `build { engine, arch[], slots, rootless, cache_gib }` (H11); `jobs_scheduled`, `jobs_one_off`, `jobs_exec_mode`
    (H19); `volume_drivers[]`, `volume_io_limits`, `volume_encryption`, `bind_mounts` (H13); `route_api`,
    `route_features[]`, `storage_classes[]`, `rwx_classes[]`, `volume_snapshots`, `volume_expansion`, `autoscaling`,
    `operators[]`, `network_policy_enforced`, `load_balancer`, `dual_stack`, `raw_manifests`, `release_commands` (H07);
    `isolation_levels[]`, `user_namespaces`, `mac` (H30, which also verifies `network_policy_enforced`); `edge_modules[]`
    (H06: a node edge's modules, `layer4` and `rate_limit`, as its agent reports them). H30 adds the
    column `p_compute.targets.trust_domain`. A key no adapter reports reads as absent, never as true.
7b. **The target directory** (H07): slot `TargetDirectory` in `crates/contracts/deploy`, filled by `compute`:
    `create(&mut PgConnection, TargetDraft) -> TargetId`, `issue_agent_enrollment(&mut PgConnection, target,
    AgentRole) -> SingleUseToken`, `link(target) -> Option<AgentLink>`, so an adapter plugin (Kubernetes, VM hosts)
    registers its targets and in-target agents without depending on `compute`.
8. **Health** comes from adapters (node heartbeat age; cluster API reachability); `unreachable` targets keep their
   workloads (agents keep running what they last applied, architecture §5.1) and pause new applies.

### 3.3 Placement

9. **A placement is valid** when: the caller can use the target (workspace target in the same workspace, or a
   platform target offered to it); every capability the workload needs is present; the target is not `deleting`;
   labels/constraints match (H26 extends with scheduling constraints).
9a. **Workspace placement policy** (the provisioner's versioned target policy of spec 018, generalised from agent
    machines to every resource): `p_compute.placement_policies (workspace_id, version, allowed_target_kinds[],
    allowed_regions[] (data residency), min_isolation (H30), max_hourly_cost (an H24 estimate), created_by,
    created_at)`; the newest version applies, older ones stay for audit. Placement validation (decision 9) checks it;
    a refusal names the rule. No policy = everything decision 9 allows.
10. **The environment default** (H01 decision 4 `default_placement`) applies when a resource has none.
11. **Changing placement** = generation bump; the deploy program creates on the new target, waits for health,
    switches routes (H06), then destroys on the old target. Data-bearing kinds refuse a move unless their spec
    (H13, H14) provides the data move.

### 3.4 The deploy program

12. **`deployments.rollout`** (exclusivity group `resource-lifecycle`, `Queue`): resolve the release (H01) → `plan` →
    (if the plan needs approval and the caller did not bring it, wait for it: H23 rules through H10's hook) → `apply` →
    poll `observe` until every process is ready or the rollout timeout (default 10 min) → report status, set
    `observed_generation`, move the environment pointer → on failure, H10's automatic rollback policy. **A running
    rollout is never interrupted:** a newer release or generation bump queues behind it (H10 decision 2 owns this rule
    and the rollout strategy object); it is superseded only when a user cancels it (or deletes the resource), and
    cancel compensation keeps the previous release serving.
13. **Reports reuse the existing lifecycle rules** of `DeploymentReports` (terminal is sticky; a URL is learned
    once; the platform never invents a status) for workload deployments too: a deployment row per rollout in
    `p_deployments.deployments` with `release_id`, `target = tgt_…`.

### 3.5 Conformance

14. **`compute-conformance`** scenarios (each adapter runs all those its capabilities claim): deploy one process;
    update the image; update configuration only; scale up/down; health check failing → not ready; crash loop →
    `degraded`; rollback to the previous release; logs stream (bounded, resumes); exec round-trip; metrics present;
    destroy leaves nothing (an orphan scan through `observe`); export produces artefacts that re-import (H37);
    idempotency (apply twice with one key → one effect); unreachable → paused, not failed.
15. **Every adapter's CI** runs the suite: the fake in unit CI; the node adapter against `node-sandbox` (H04); the
    Kubernetes adapter against `kube-sandbox` (H07). Skips are named per adapter (the `platform-conformance`
    `implemented` list pattern) and must match the adapter's `Capabilities`; a missing trait method or an unlisted
    skip fails the build. End-to-end runs on a real server and a real cluster are recorded as well.

## 4. Plugin and crate surface

| Crate | Tier | Change |
|---|---|---|
| `crates/contracts/deploy` | T1 | `workload_target` module: trait, `Plan`, `Observed`, `Capabilities`, `TargetError`, registry slot `WorkloadTargets`, slot `TargetDirectory` (decision 7b) |
| `crates/contracts/resources` | T1 | `Placement` slot (validator the `compute` plugin fills) |
| `crates/plugins/compute` | T4 | `p_compute.targets`, `target_offers`, `placement_policies`, backfill from servers, target API, placement validation, `TargetDirectory` |
| `crates/plugins/resources` | T4 | the plan dry run action (decision 2) through the `WorkloadTargets` and `Placement` slots |
| `crates/plugins/deployments` | T4 | `deployments.rollout` program; rows for workload deployments |
| `crates/plugins/deploy-fake` | T4 | `WorkloadTarget` fake with fault profiles |
| `crates/compute-conformance` | T6 | scenario suite (library + `cargo test` harness per adapter) |
| `packages/plugins/compute` | — | Targets page (list, detail with capabilities and health) |

## 5. Surfaces

REST under each owning plugin's prefix: `/v1/compute/targets` (list both scopes, get, create for
`fake`/`kubernetes`/`gitops` — node targets come from servers), `/v1/compute/targets/{id}`,
`/v1/compute/targets/{id}/capabilities`, `/v1/compute/placement-policies`; `/v1/resources/{id}/plan` (dry run, served by
the `resources` plugin); CLI `ever-one targets …`, `ever-one placement-policy …`, `ever-one resources plan <id>`; MCP
tools; console Targets page, the workspace placement-policy settings and the plan preview dialog.

## 6. Acceptance criteria

- **A-H03-1** Existing Zero deploy tests pass unchanged; `DeployTarget` is untouched (a compile-time test asserts its
  method set).
- **A-H03-2** Backfill creates one node target per server; creating/deleting a server creates/tombstones its target in
  the same transaction.
- **A-H03-3** Placement refusals for each capability (matrix test with a known-good placement as control).
- **A-H03-4** Cross-workspace isolation: no read, list, placement or plan across workspaces; platform targets only via
  offers.
- **A-H03-5** The conformance suite passes on `workload-fake` under every fault profile.
- **A-H03-6** A rollout with a crash injected at each program step converges exactly once (H02 harness).
- **A-H03-7** A placement move creates-before-destroys and never leaves both stopped (fake observes).
- **A-H03-8** The plan dry run is available on REST, CLI, MCP and console and makes no change (fake counts zero writes).
- **A-H03-9** A placement policy refuses a target kind, region, isolation level or cost estimate outside it, naming
  the rule; a known-good placement inside the policy passes; a new policy version applies to the next placement only.
- **A-H03-10** A release arriving during a running rollout queues and starts after it ends; a user cancel supersedes
  the running rollout at its next boundary and the previous release keeps serving (fake observes; random arrivals).
- **A-H03-11** A workspace placed on a platform target sees the target and its own processes, never the platform
  service workspace's servers (404 on direct read); a dedicated offer is invisible to every other workspace.
- **A-H03-12** The additive members of decisions 1a, 7a and 7b default to `Unsupported`/absent: an adapter that
  implements none of them compiles and passes the base suite; the capability schema rejects an unknown key.

## 7. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H03-1 | `DeployTarget` and `WorkloadTarget` | Two contracts until Zero renders move onto workloads (H21); then `DeployTarget` becomes an adapter over `WorkloadTarget` (nothing is removed; constitution X). |
| Q-H03-2 | Rollout timeout default | 10 minutes, per resource override up to 60. |
| Q-H03-3 | Platform targets a workspace sees | Only those offered by plan or by staff grant (`target_offers`). |
| Q-H03-4 | A newer release during a running rollout | It queues (H10 decision 2); it supersedes the running one only on a user's cancel. |
| Q-H03-5 | Default workspace placement policy | None (everything decision 9 allows); plans may ship a default later (H24). |

## 8. Constitution check

I (contract in `deploy`, adapters are plugins, the fake is the second provider) ✓ · III (export verb on every
adapter) ✓ · IV (target health and deployment status live) ✓ · VI ✓ · VII (conformance with fault injection;
controls) ✓ · VIII (fake + node adapter need no extra service) ✓ · IX ✓ · XII ✓ · XIII (D-H0) ✓.
