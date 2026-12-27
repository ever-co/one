# Plan H01: the resource model

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model (`p_resources`, migrations owned by the `resources` plugin)

```sql
CREATE TABLE p_resources.environments (
  id TEXT PRIMARY KEY,                -- env_<ulid>
  workspace_id TEXT NOT NULL, project_id TEXT NOT NULL,
  name TEXT NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('production','preview','development','custom')),
  protected BOOLEAN NOT NULL DEFAULT false,
  default_placement JSONB,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX environments_name ON p_resources.environments (project_id, name) WHERE deleted_at IS NULL;

CREATE TABLE p_resources.resources (
  id TEXT PRIMARY KEY,                -- res_<ulid>
  workspace_id TEXT NOT NULL, project_id TEXT NOT NULL,
  environment_id TEXT NOT NULL REFERENCES p_resources.environments(id),
  kind TEXT NOT NULL, name TEXT NOT NULL,
  spec JSONB NOT NULL, spec_version INT NOT NULL,
  placement JSONB, status JSONB NOT NULL DEFAULT '{"phase":"pending-target"}',
  generation BIGINT NOT NULL DEFAULT 1, observed_generation BIGINT NOT NULL DEFAULT 0,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  deleted_at TIMESTAMPTZ, purge_after TIMESTAMPTZ
);
CREATE UNIQUE INDEX resources_name ON p_resources.resources (environment_id, name) WHERE deleted_at IS NULL;
CREATE INDEX resources_project ON p_resources.resources (project_id, environment_id) WHERE deleted_at IS NULL;

CREATE TABLE p_resources.releases (
  id TEXT PRIMARY KEY,                -- rel_<ulid>
  resource_id TEXT NOT NULL REFERENCES p_resources.resources(id),
  environment_id TEXT NOT NULL,
  workload JSONB NOT NULL, workload_hash TEXT NOT NULL, config_hash TEXT NOT NULL,
  source JSONB NOT NULL, reason TEXT, created_by TEXT,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
-- immutability: BEFORE UPDATE OR DELETE → RAISE, except the pruning function (SECURITY DEFINER, retention rule)

ALTER TABLE p_resources.environments ADD COLUMN labels JSONB NOT NULL DEFAULT '{}';   -- spec decision 26
ALTER TABLE p_resources.resources    ADD COLUMN labels JSONB NOT NULL DEFAULT '{}';
CREATE INDEX resources_labels ON p_resources.resources USING gin (labels jsonb_path_ops) WHERE deleted_at IS NULL;

CREATE TABLE p_resources.archive (                    -- spec decision 11a; pruned after 90 days
  subject_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, kind TEXT NOT NULL,
  snapshot JSONB NOT NULL, purged_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
```

Columns other specs add to these tables through their own expand migrations (spec §3.8): `resources.ref_key`,
`preview_of`, `expires_at`, `disposable` + index `(environment_id, name, ref_key)` (H12); `environments.settings` (H10),
`environments.security` (H30); tables `canvas_layouts`, `stars`, `onboarding_dismissals` (H25). This plugin accepts them
as additive migrations in its own migration directory, each owned by the spec that needs it.

`p_projects.projects.kind TEXT NOT NULL DEFAULT 'zero' CHECK (kind IN ('zero','app'))`;
`p_deployments.deployments.release_id TEXT` (nullable). Backfill: for every existing project create the three
built-in environment rows (+ custom ones from the last mirrored `ever.yml`), in an expand-only migration; nothing
is dropped.

## 2. Contracts

- `crates/contracts/resources`: `pub struct KindRegistration { id, schema: &'static str, compile: fn(&Spec,
  &EnvCtx, &Resolver) -> Result<Workload, Problems>, permissions, console_component }`; `ResourceKinds` slot
  (registry the plugin host fills during activation, the existing slot pattern); `schema::Validator` (moved from
  `apps::schema` with `pub use` left behind so `apps` compiles unchanged).
- `crates/contracts/deploy::workload`: types per spec §3.4, `Workload::canonical_json()`, `Workload::hash()`,
  `schemars` JSON Schema export, `serde(deny_unknown_fields)`; every later optional field is
  `#[serde(skip_serializing_if = "Option::is_none")]` (or empty-vector skip) so old hashes stay stable (A-H01-14).
- `crates/contracts/resources` (spec §3.8): `KindRegistration { …, outputs: &'static [OutputDecl], edges: fn(&Spec) ->
  Vec<EdgeDecl> }` with empty defaults (a `const fn` builder so existing registrations need no edit);
  `MaintenanceWindow` (+ `next_open`, `contains`, serde as `{"days":["sun"],"start_utc":"02:00","minutes":120}`, the
  shape H28/H29 already store); slot shells `Releases` (`create(&mut PgConnection, NewRelease) -> ReleaseId`,
  `keep_set(scope) -> Vec<Digest>`), `Resources` (`create_instance`, `remove_instance`; H12 fills the request type),
  `Placement` (validator the `compute` plugin fills), `ObjectResolvers` (`register(prefix, resolver)`). This plugin
  fills `Releases`, `Resources` and its own `ObjectResolvers` entries (`env_`, `res_`, `rel_`).

## 3. The `resources` plugin

- Actions (action layer, the existing pattern): one module per action, each writing domain change + outbox event
  + audit row in one transaction.
- HTTP: the plugin's router, mounted by the host at `/v1/resources/` (environments, resources, releases, import,
  export; paths in spec decision 20), OpenAPI from handlers (utoipa).
- `resources.clone` (spec 8a), `import` with `plan: true` (spec 19; the same diff code as the console dialog), label
  writes with the `ever.*` guard (spec 26).
- Topic `resources`; event field allow-list per spec decision 22.
- Schedules: `releases.prune` (daily), `resources.purge` (hourly: tombstones past `purge_after` are handed to the
  destroy program of H02 — without H02, purge only rows that never had a placement; every purge writes the `archive`
  snapshot in the same transaction), `resources.archive_prune` (daily, 90 days).
- Zero mirror: subscribe to the `projects` watch event (`project.config_changed`) to refresh custom environment
  rows; Git-first writes go through the existing `projects` Git writer (read-merge, attributed).

## 4. `apps` changes

- `schema/ever-app.v2.schema.json`; `manifest::v2` types; `validate` dispatches on `schema_version`.
- `import`: v2 → resources through the `ResourceKinds` registry (no direct dependency on `resources`; the
  registry is in the contract crate); `export`: resources → v2.
- The v1 render and its fixture are untouched; a test asserts the v1 code path does not read any v2 field.

## 5. Frontend

`packages/plugins/resources`: routes `/projects/:p/environments`, `/projects/:p/resources`, the resource header
(name, kind icon, environment chip, phase badge, converging indicator) exported for kind plugins. Live via
`useLiveQuery` on topic `resources`.

## 6. Tests

Unit (validator, hash, compile of a fake kind), integration on real Postgres (migrations on the seeded corpus;
immutability trigger; tombstone/restore; Git-first custom environment through `vcs-fake`), e2e (create project,
environment, resource; surface parity), the at-rest secret proof extended to `p_resources`.

## 7. Phases

1. Contracts + migrations + backfill (no behaviour change; A-H01-1 green); `MaintenanceWindow`, slot shells, the
   additive `KindRegistration` fields (A-H01-14, 15).
2. Actions + REST + CLI + MCP for environments and resources; ids, labels, clone, archive (A-H01-11, 13, 16).
3. Releases + `deployments.release_id` for Zero.
4. Manifest v2 + import/export + `import --plan` (A-H01-12).
5. Console pages + docs (`docs/platform/projects.md`, `environments.md` updated; new `resources.md`).
