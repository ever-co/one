# Spec H01: The resource model — projects, environments, resources, releases, and App manifest v2

**Parents:** decision D-H0 (below); [spec 001 plan](../001-platform/plan.md) §3.11 (an app catalogue adds app entities
with no core change); spec 021 §8 ("Not in v1": volumes, per-tenant, images outside `ghcr.io/ever-co`, applying);
[target architecture](../hosting/01-target-architecture.md) §3.

---

## 0. Decision D-H0: Ever One hosts any app

Ever One hosts any application, not only Ever Zero apps: the applications Ever builds and the applications customers
build and deploy with Ever One. That takes every feature such hosting needs: many apps, databases, Kubernetes, and
also VPS and other SSH hosts (fleets at Hetzner and other providers).

Constitution XIII makes a behaviour that breaks a rule of [spec 001](../001-platform/rules.md) a defect "without a
numbered decision". D-H0 is that decision for every H-spec: Ever One's scope is the platform of spec 001 **plus**
general application hosting. Every Zero path keeps its behaviour and its tests.

## 1. What this adds

| Piece | Where |
|---|---|
| **Environments as rows**: built-in `production`, `preview`, `development`, plus custom ones, each with protection, default placement and a variable scope | new plugin `resources`, schema `p_resources` |
| **Resources**: a typed envelope (kind, name, environment, placement, desired spec, observed status) with kinds registered by plugins | `p_resources.resources`; contract `crates/contracts/resources` (`ResourceKinds` slot) |
| **The workload spec**: the target-neutral form every resource kind compiles to | `crates/contracts/deploy` (`workload` module, next to `DeployTarget`) |
| **Releases**: immutable (image digests + configuration snapshot + workload hash) | `p_resources.releases`; `p_deployments.deployments.release_id` |
| **App manifest schema v2** (`ever-app.json`), a strict superset of v1 | `crates/plugins/apps/schema/ever-app.v2.schema.json` + spec contracts |
| **Projects without a data repo** (`kind = 'app'`), next to Zero projects | `crates/plugins/projects` migration |
| API, CLI, MCP, console list views for all of the above | `resources` plugin halves |

## 2. User scenarios

1. **A team creates an app project (P1).** They create project `shop` (kind `app`, no data repo), get
   `production`, `preview`, `development`, add a custom `staging`, and add a resource `web` of kind `app` with source
   `ghcr.io/acme/shop:1.4` placed on a target. *Test:* the API returns the environments and the resource with
   `status.phase = pending-target` until a target exists (H03).
2. **A Zero project is unchanged (P1).** An existing Zero project lists its environments as rows mirrored from
   `ever.yml environments:`; its deployments, pointers and previews behave exactly as before. *Test:* the whole
   existing deployments/hosting suite passes unchanged; a migration test on a seeded corpus shows identical API
   output for Zero projects.
3. **A release is immutable (P1).** Deploying `web` creates release `rel_…` with the image digest (a tag is
   resolved to a digest at release time) and the configuration snapshot; changing a variable creates a new release;
   rolling back points the environment at the previous release with no rebuild. *Test:* an attempt to update a
   release row fails (database trigger); rollback creates no build.
4. **An App manifest v1 still renders byte-for-byte (P1).** `ever-one apps render examples/apps/acme-shop.app.json`
   produces exactly the committed fixture. *Test:* the existing render test, unchanged.
5. **An App manifest v2 imports as resources (P2).** `ever-one resources import ever-app.json --project shop`
   creates one resource per process group, its volumes, jobs and database resources. *Test:* import → export
   round-trips to an equal manifest.

## 3. Decisions

### 3.1 Ownership and boundaries

1. **A new plugin `resources`** owns environments, resources, releases and placements. It depends on no plugin;
   other plugins register **resource kinds** into the `ResourceKinds` slot of the new contract crate
   `crates/contracts/resources` (T1). Kinds of this program: `app`, `static`, `stack` (H05/H07/H11), `database`
   (H14), `service` (H22), `job` (H19), `volume` (H13), `tenant-instance` (H20), `zero-site` (H21), `vm` (H31).
2. **A kind registration** gives: the kind id, its JSON Schema (the same fail-closed validator as spec 021 §3.2
   decision 9, moved from `apps` to the contract crate so every kind uses it), a `compile(spec, env, resolved
   refs) → Workload` function, the kind's permission tokens, and its console component id.
3. **Projects gain a `kind`**: `zero` (default; every existing row) or `app`. An `app` project has no data repo,
   no registry pointer, and no Zero-only surface (`surfaces`, the assistant's data-repo tools); its resources name
   their own sources (H08). A `zero` project may also have resources (a Zero site plus a database, for example).

### 3.2 Environments

4. **Rows, with the existing names.** `p_resources.environments (id env_…, project_id, name, kind, protected,
   default_placement, created_at, deleted_at)`. `kind` ∈ `production`, `preview`, `development`, `custom`. The
   three built-ins are created with every project; names are unique per project; a custom name matches
   `^[a-z][a-z0-9-]{0,30}$` and is not a built-in name. `production` is `protected` by default (H23 uses it).
5. **Zero projects stay Git-first** (constitution III): their custom environments come from `ever.yml
   environments:`; the rows are a mirror the `projects` watch refreshes; creating a custom environment from the
   console on a Zero project writes `ever.yml` first (read-merge, attributed commit), as for every other `ever.yml`
   selection.
6. **Preview is one environment with many refs** (`ref_key`; spec 001 D17, rule R151). H12 adds per-ref databases and
   lifetimes on top of this `ref_key` model.

### 3.3 Resources

7. **The envelope:** `p_resources.resources (id res_…, workspace_id, project_id, environment_id, kind, name, spec
   jsonb, spec_version int, placement jsonb, status jsonb, generation bigint, observed_generation bigint,
   created_by, created_at, updated_at, deleted_at)`. `name` matches `^[a-z][a-z0-9-]{0,40}$`, unique per
   (project, environment). `generation` increments on every spec or placement change; a target reports
   `observed_generation` when it has converged (H02, H03). The console shows "converging" while they differ.
7a. **Identifiers are typed and time-ordered:** `<prefix>_<ULID>` (`env_`, `res_`, `rel_` here; every hosting spec
    uses the same form for its own objects, never a bare UUID), so the type is visible in every id and ids sort by
    creation time. Each owning plugin registers its prefixes in the `ObjectResolvers` slot of
    `crates/contracts/resources` (H25, H36), which answers the global "what is this id" lookup after the owning plugin's own
    access check.
8. **A resource exists per environment.** The same logical service in `production` and `staging` is two resources
   linked by a shared `name`; "promote" (H10) copies a release from one to the other. This keeps per-environment
   placement, sizing and variables explicit (spec 021 §3.1 decision 7's rule: explicit values, no templating).
8a. **Clone** (`resources.clone { resource, to_environment | to_project, name? }`) creates a new resource with the
    same spec, placement hints and variable **references**; it never copies secret values, volume contents or
    database data. A data copy is an explicit option that starts the owning plugin's program (H13 volume clone, H14/H29
    restore or fork). `resources.move` (decision 20) changes the placement of the same resource; clone makes a new one.
9. **Placement** = `{ "target": "<target id>", "pool": optional, "constraints": {...} }` (H03 defines targets and
   validation). Changing placement is a resource update; moving data-bearing resources is an H13/H14 operation.
10. **Status** is written only by programs (H02) from target reports: `phase` ∈ `pending-target`, `pending`,
    `deploying`, `running`, `degraded`, `failed`, `stopped`, `deleting`; plus conditions (`type`, `status`,
    `reason`, `message`, `since`). The platform never invents a status (the `deploy` contract's existing rule).
11. **Delete is a tombstone with a grace period** (default 7 days; `projects` already has tombstones). The
    destroying program (H02) first offers an export (constitution III; data-bearing kinds produce one per spec 019's
    format) and refuses to destroy a data-bearing resource without either an export or an explicit
    `--no-export` confirmation recorded in the audit.
11a. **Deleted-record archive:** when a tombstone is purged, the resource row and its release rows are written as one
     JSON snapshot to `p_resources.archive (subject_id, kind, snapshot jsonb, purged_at)` and kept 90 days (Q-H01-8),
     so staff can explain or rebuild a deleted resource's definition. The snapshot holds no secret value (releases
     hold references, decision 15) and no data (exports are decision 11's job).

### 3.4 The workload spec

12. **One target-neutral struct**, in `crates/contracts/deploy::workload` (serde, JSON Schema generated):
    `Workload { processes[], routes[], volumes[], jobs[], depends_on[] }`; `Process { name, image: ImageRef
    (registry, repository, digest), command, args, env: [EnvVar { name, value | secret_ref | resource_ref }],
    ports: [{ name, port, protocol: tcp|udp, expose: public|internal|none }], probes { startup, liveness,
    readiness: http|tcp|exec }, resources { cpu_millis, memory_mib, ephemeral_mib }, replicas, restart:
    always|on-failure|never, mounts[], user, termination_grace_seconds }`; `Route { name, hosts[], path, process,
    port, sse, body_limit, auth: none|basic|platform }`.
13. **The workload hash** is SHA-256 of the canonical JSON (sorted keys, no whitespace); two workloads are equal
    iff their hashes are equal. Targets diff by hash per process.
14. **Values are resolved at release time**: tags → digests; `resource_ref` (e.g. a database's URL) → a secret
    reference, never a value; `secret_ref` stays a reference until the agent fetches it just in time (architecture
    §2 principle 7).

### 3.5 Releases

15. **Immutable rows:** `p_resources.releases (id rel_…, resource_id, environment_id, workload jsonb,
    workload_hash, config_hash, source jsonb (commit, ref, build id, image digests), created_by, reason, created_at)`
    with an `UPDATE`/`DELETE` trigger that raises. A release holds non-secret configuration values and secret
    **references**; never secret values.
16. **Zero renders are releases too:** a `zero-site` release's workload names the existing `render_id`; the
    `deployments` plugin's existing rows gain `release_id` (nullable for old rows). `repoint` stays the promote and
    rollback mechanism for Zero targets.
17. **Retention:** the last 50 releases per resource and every release currently pointed at are kept; older ones
    are pruned by a schedule (images are garbage-collected by H11's registry policy, not here).

### 3.6 App manifest v2

18. **`schema_version: 2`, a strict superset of v1.** v1 documents validate and render unchanged (the render test and
    fixture are the proof). v2 adds:
    - `images.<role>`: any OCI reference (`registry/repo`), with optional `pull_secret` (a secret reference); the
      `ghcr.io/ever-co/*` restriction stays for fleet apps rendered to the fleet's GitOps repository (spec 021 Q21-12) and
      is lifted elsewhere;
    - `processes[].volumes` and top-level `volumes` (H13), `jobs` (H19), `databases[]` of any engine H14 supports
      (v1's single Postgres `database` stays valid);
    - `modes: ["per_tenant"]` accepted by the schema (H20 defines it; while it is not built the checks refuse it, as v1
      does);
    - `build` per image role (H11: `dockerfile`, `detect`, `static`), `placement` hints, `env` per custom
      environment;
    - `kind: "template"` for catalog templates (H22) with `inputs` and generated values.
19. **Import/export:** `ever-one resources import <manifest> --project <p>` creates/updates resources (idempotent
    by name); `ever-one resources export --project <p> [--env <e>]` writes a v2 manifest. A round trip is equal.
    `import --plan` is the declarative dry run: it prints, per resource, `create`, `update` (with the changed field
    paths) or `unchanged`, and the resources present in the project but absent from the manifest (never deleted by
    an import; `--prune` lists them for an explicit delete), and writes nothing. The console's import dialog shows
    the same plan before it applies.

### 3.7 Surfaces (constitution IX)

20. **Actions:** `environments.create|update|delete`, `resources.create|update|move|clone|delete|restore`,
    `releases.list|get`, `resources.import|export` (import with `plan`). Each is one action-layer entry exposed as REST
    under the `resources` plugin's prefix (the program's route rule: a plugin's routes live under `/v1/<plugin id>/…`):
    `/v1/resources/environments?project={p}`, `/v1/resources/environments/{env}`, `/v1/resources?project={p}`,
    `/v1/resources/{id}`, `/v1/resources/{id}/releases`, `/v1/resources/releases/{rel}`, `/v1/resources/import`,
    `/v1/resources/export`; CLI (`ever-one env …`, `ever-one resources …`), MCP tools, and the console.
21. **Permissions:** `resources:read`, `resources:write`, `resources:delete`, `environments:manage` (admins by
    default); H23 adds per-environment bindings. Members without access get 404 (the tenancy rule).
22. **Real time:** topic `resources` (workspace-scoped) with the allow-listed fields `id, project_id,
    environment_id, kind, name, phase, generation, observed_generation, updated_at`.

### 3.8 Contract additions for other specs (additive; each built with the spec named)

23. **Kind registration fields:** `KindRegistration` gains `outputs: &'static [OutputDecl { name, secret }]` (H09
    decision 8: the values other resources may reference, e.g. `internal_url`, `password`) and `edges: fn(&Spec) ->
    Vec<EdgeDecl>` (H25: the project canvas). Both default to empty, so a kind that declares neither compiles unchanged.
24. **Slots in `crates/contracts/resources`:** `Releases` (`create`: the immutable row of decision 15, called by H10's
    pipeline with H09's resolved configuration; `keep_set`: the image digests decision 17's retention keeps, read by
    H11's registry GC and H05's image prune), `Resources` (`create_instance` / `remove_instance` for per-ref instances,
    H12), `Placement` (H03; it consults H14's licence classes and H30's isolation rules), `ObjectResolvers` (decision
    7a).
25. **Per-ref instances (H12):** `p_resources.resources` gains `ref_key TEXT NOT NULL DEFAULT ''`, `preview_of`,
    `expires_at` and `disposable`; the unique name index becomes `(environment_id, name, ref_key)` (H12 owns the expand
    migration and drops the older index in its contract step). Base resources keep `ref_key = ''`.
26. **Labels** (what the console calls tags): `labels jsonb` (`key=value`, H23 decision 7's key and value rules, at
    most 32 per object; `ever.*` keys are system-set and read-only) on environments and resources, as on projects.
    One label set serves console grouping and filters (H25), deploy-by-label fan-out (H10 Q-H10-8) and H23's access
    conditions; it is part of the resource row, not of the workload, so relabelling never creates a release.
    Favourites are H25's per-person `stars`. Naming: Q-H01-7.
27. **Environment settings columns:** `settings jsonb` (H10: `deploy_windows`, `allowed_sources`, group concurrency)
    and `security jsonb` (H30: `isolation_min`, …) on `p_resources.environments`, each added by its owning spec's expand
    migration and written through `environments.update`.
28. **`MaintenanceWindow`** lives in this crate: `MaintenanceWindow { days: [Weekday], start_utc: "HH:MM", minutes }`
    with `next_open(after) -> Interval` and `contains(at)`; `None` means "any time". Waiting for a window is H02's gate
    (H02 decision 9a). H26 (node maintenance), H28 (cluster upgrades), H29 (database maintenance), H30 (host patching)
    and H31 (VM host work) each store one window per subject in their own tables.
29. **Workload additions** in `crates/contracts/deploy::workload` (additive): `Process.autoscale` (H07, H26),
    `Process.metrics { port, path }` (H16), `Process.runtime` and `resources.gpu` (H05 decisions 10a, 11a),
    `WorkloadVolume`/`Mount` (H13), `Job` (H19), `machine: Option<MachineSpec>` (H31). Canonical JSON omits absent
    optional fields, so a workload that does not use a new field keeps its hash (decision 13).
30. **`prevent_destroy`** (H25 decision 13a): a boolean on the envelope, `p_resources.resources.prevent_destroy
    BOOLEAN NOT NULL DEFAULT false`, on by default for data-bearing kinds (the kind registration says which) in
    protected environments. `resources` enforces it on every surface: a delete answers `prevent_destroy_set` until a
    holder of `delete` on the resource clears the flag (audited), and a delete inside a program (environment teardown,
    project delete) stops at that resource with the same error instead of skipping it.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/resources` | T1 | new: `ResourceKinds` slot, `KindRegistration`, the fail-closed schema validator (moved from `apps`, re-exported there), `MaintenanceWindow`, slot shells `Releases`, `Resources`, `Placement`, `ObjectResolvers` (decisions 24, 28) |
| `crates/contracts/deploy` | T1 | new module `workload` (types, canonical hash, JSON Schema); `DeployTarget` untouched |
| `crates/plugins/resources` | T4 | new plugin: migrations `p_resources`, actions, HTTP surface, topics, schedules (release pruning) |
| `crates/plugins/projects` | T4 | `kind` column (`zero` default), app projects skip data-repo checks |
| `crates/plugins/deployments` | T4 | `release_id` column; Zero releases recorded |
| `crates/plugins/apps` | T4 | schema v2 file, v2 types, `import`/`export` mapping to resources via the contract; v1 path unchanged |
| `packages/plugins/resources` | — | environment and resource list pages, the resource header component other kinds reuse |
| `crates/server` | T5 | composition line, feature `plugin-resources` (default on) |

## 5. CLI

`ever-one env list|create|delete`, `ever-one resources list|get|create|update|move|clone|delete|restore|import|export`
(`import --plan`), `ever-one releases list|get`. JSON output with `--json`; exit codes 0/1/2 as the existing CLI.

## 6. Acceptance criteria

- **A-H01-1** Every existing integration and e2e test passes unchanged (Zero behaviour identical).
- **A-H01-2** New projects get the three built-in environments; custom names follow decision 4; duplicates → 409.
- **A-H01-3** A Zero project's custom environment created in the console is committed to `ever.yml` before the row
  exists (fake VCS asserts the commit; a failing commit leaves no row).
- **A-H01-4** Resource names, generations and statuses follow decisions 7–10; a status write outside a program is
  impossible (no HTTP route writes `status`; test enumerates routes).
- **A-H01-5** Releases are immutable (trigger test with a known-good control that updates a non-release row).
- **A-H01-6** The workload hash is stable across key order and whitespace (property test) and differs on any field
  change (mutation test over every field).
- **A-H01-7** No release row, log or event contains a secret value (the existing at-rest proof extended to
  `p_resources`; a planted secret proves the check can fail).
- **A-H01-8** The v1 render fixture is byte-identical; v2 import→export round-trips (property test over
  generated manifests).
- **A-H01-9** Every action is reachable from REST, CLI and MCP (the existing surface-parity test covers the new
  actions).
- **A-H01-10** Delete makes a tombstone; restore within the grace period brings the resource back with the same id;
  destroy of a data-bearing resource without export or recorded confirmation is refused; purge writes the archive
  snapshot of decision 11a (without secret values: a planted secret proves the check).
- **A-H01-11** Every id this spec creates matches `^(env|res|rel)_[0-9A-HJKMNP-TV-Z]{26}$` and ids sort by creation time
  (property test); an id pasted into the global lookup resolves only for a caller who can read it (404 otherwise).
- **A-H01-12** `resources import --plan` reports exactly the changes a following `import` makes and writes nothing (row
  and outbox counts unchanged; property test over mutated manifests); resources missing from the manifest are listed,
  never deleted without `--prune` and a confirmation.
- **A-H01-13** Clone copies spec and references only: a planted secret value and a volume's data are absent from the
  clone; the data-copy option starts the owning plugin's program.
- **A-H01-14** The contract additions of §3.8 are additive: a kind without `outputs`/`edges` compiles; golden workload
  hashes recorded before the §3.8 fields existed are unchanged.
- **A-H01-15** `MaintenanceWindow::next_open`/`contains` are correct across week wrap and windows that cross midnight
  (property test against a brute-force minute scan).
- **A-H01-16** Labels follow decision 26 (key/value rules, 32 per object, user writes to `ever.*` refused); a list
  filtered by a label selector stays inside the list budget on the seeded corpus.

## 8. Not in this spec (named)

Targets and placement validation (H03); running anything (H03–H07); builds (H11); per-environment role bindings
(H23); per-tenant instances (H20); moving data between targets (H13, H14); preview instances and their lifetimes (H12,
on decision 25's columns); the global id lookup route and the console's tags/favourites UI (H25, H36); waiting for a
maintenance window (H02).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H01-1 | Canonical source of resource definitions in `app` projects | The database, with `export`/`import` for config-as-code; H48 adds syncing with a repository file. Zero projects stay Git-first. |
| Q-H01-2 | `staging` as a built-in environment | Not built in: Zero has three built-ins; `staging` is a custom environment the console offers as a one-click suggestion. |
| Q-H01-3 | One resource per environment, or one with per-environment overrides | Per environment (decision 8), linked by name; the console groups them. |
| Q-H01-4 | Release retention | 50 per resource plus every pointed-at release. |
| Q-H01-5 | Tombstone grace period | 7 days, the same as for projects. |
| Q-H01-6 | Limits per plan (projects, resources, environments) | None in H01; H24 sets quotas. |
| Q-H01-7 | The name of the `key=value` metadata on projects, environments and resources | `labels` (H23's column name, the same word as server and Kubernetes labels); the console calls them tags. |
| Q-H01-8 | Archive retention for purged resources | 90 days, then deleted. |
| Q-H01-9 | Deleting a project that still holds live resources | **Refused**, as a custom environment that holds resources is: `409 not-empty` naming how many of each kind (`3 resources (2 app, 1 database)`), never a name, on every surface; tombstones do not count and cannot be restored into the deleted project (`409 project-deleted`). The projects plugin asks every registered `ProjectHolder` (registry `ProjectHolders` in the project-registry contract; `resources` registers one) before it touches the registry entry, and again while each holder holds the project against new things (`resources`: the project's advisory lock, exclusive, in a transaction of its own, which every creation of a resource takes shared before it checks the project) until the row's removal has committed, so a resource made at the same moment is counted or refused. A deployed Zero project holds a platform-made `zero-site` resource per deployed environment, so it is refused until those are deleted too. The read-only report in `docs/platform/resources.md` lists resources whose project is gone. |

## 10. Constitution check

I (a plugin, kinds through a contract, no sibling edges) ✓ · II (no new third-party dependency) ✓ · III (Zero stays
Git-first; releases hold references, not secret values; export before destroy) ✓ · IV (topic with allow-listed
fields) ✓ · V (list endpoints budgeted on the seeded corpus) ✓ · VI (this spec) ✓ · VII (A-H01-1…16 with controls)
✓ · VIII (no new required service) ✓ · IX (four surfaces) ✓ · X (no existing data touched) ✓ · XI (console pages in the
shell) ✓ · XII (docs describe only what exists) ✓ · XIII (D-H0) ✓.
