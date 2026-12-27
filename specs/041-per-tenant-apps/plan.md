# Plan H20: per-tenant apps

Spec: [spec.md](spec.md). Constitution check: spec §8. Needs H01, H02, H03, H06, H10 and H14; H07 and H30 for Kubernetes
and sandboxed placements (node targets work without H07).

## 1. Data model

`apps` plugin (expand-only):

```sql
ALTER TABLE p_apps.apps ADD COLUMN vendor_workspace_id TEXT;          -- NULL = the installation's own apps
CREATE TABLE p_apps.app_versions (
  app_id TEXT NOT NULL REFERENCES p_apps.apps(id),
  version TEXT NOT NULL CHECK (version ~ '^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$'),
  track TEXT NOT NULL DEFAULT 'stable' CHECK (track IN ('stable','beta','canary')),
  manifest JSONB NOT NULL,                       -- v2, every image a digest
  compatibility JSONB NOT NULL,                  -- {min_upgrade_from, downgrade_safe}
  notes TEXT, published_by TEXT NOT NULL, published_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (app_id, version)
);
-- BEFORE UPDATE OR DELETE → RAISE (immutable, like p_resources.releases)
```

`app-tenants` plugin (`p_app_tenants`):

```sql
CREATE TABLE p_app_tenants.settings (
  app_id TEXT NOT NULL, app_environment TEXT NOT NULL,          -- production | custom env names
  vendor_workspace_id TEXT, tenancy_project_id TEXT NOT NULL,
  placement JSONB NOT NULL,                                     -- {targets[], strategy, max_tenants_per_target}
  max_tenants INT NOT NULL DEFAULT 1000, host_patterns JSONB,   -- vendor overrides of the manifest's hosts
  default_track TEXT NOT NULL DEFAULT 'stable', installable BOOLEAN NOT NULL DEFAULT false,
  updated_by TEXT, updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (app_id, app_environment)
);
CREATE TABLE p_app_tenants.instances (
  id TEXT PRIMARY KEY,                                          -- tin_<ulid>
  app_id TEXT NOT NULL, app_environment TEXT NOT NULL,
  vendor_workspace_id TEXT, tenant_kind TEXT NOT NULL CHECK (tenant_kind IN ('workspace','external')),
  tenant_workspace_id TEXT, external_tenant_id TEXT,
  slug TEXT NOT NULL CHECK (slug ~ '^[a-z][a-z0-9-]{1,30}$'),
  owner_workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT NOT NULL,
  resource_id TEXT,                                             -- p_resources.resources (kind tenant-instance)
  version TEXT NOT NULL, track TEXT NOT NULL, ring TEXT NOT NULL DEFAULT 'general'
    CHECK (ring IN ('canary','early','general')),
  pinned TEXT, size TEXT NOT NULL, target_id TEXT, pool_resource_id TEXT,
  state TEXT NOT NULL, state_reason TEXT, conditions JSONB NOT NULL DEFAULT '[]',
  hosts JSONB NOT NULL DEFAULT '{}', last_export_id TEXT,
  created_by JSONB NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  deleted_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX instances_slug ON p_app_tenants.instances (app_id, app_environment, slug) WHERE deleted_at IS NULL;
CREATE UNIQUE INDEX instances_external ON p_app_tenants.instances (vendor_workspace_id, app_id, external_tenant_id)
  WHERE deleted_at IS NULL AND external_tenant_id IS NOT NULL;
CREATE INDEX instances_owner ON p_app_tenants.instances (owner_workspace_id) WHERE deleted_at IS NULL;
CREATE TABLE p_app_tenants.slug_quarantine (app_id TEXT, app_environment TEXT, slug TEXT, until TIMESTAMPTZ,
  PRIMARY KEY (app_id, app_environment, slug));
CREATE TABLE p_app_tenants.rollouts (
  id TEXT PRIMARY KEY,                                          -- tro_<ulid>
  app_id TEXT NOT NULL, app_environment TEXT NOT NULL, to_version TEXT NOT NULL, track TEXT NOT NULL,
  waves JSONB NOT NULL, current_wave INT NOT NULL DEFAULT 0,
  status TEXT NOT NULL CHECK (status IN ('running','paused','halted','aborted','succeeded')),
  halt_reason TEXT, program_id TEXT, started_by JSONB NOT NULL, started_at TIMESTAMPTZ NOT NULL DEFAULT now(), ended_at TIMESTAMPTZ
);
CREATE TABLE p_app_tenants.rollout_instances (
  rollout_id TEXT NOT NULL, instance_id TEXT NOT NULL, wave INT NOT NULL,
  outcome TEXT CHECK (outcome IN ('pending','upgraded','failed','rolled_back','skipped_pinned','skipped_state')),
  detail TEXT, ended_at TIMESTAMPTZ, PRIMARY KEY (rollout_id, instance_id)
);
CREATE TABLE p_app_tenants.exports (
  id TEXT PRIMARY KEY,                                          -- tex_<ulid>
  instance_id TEXT NOT NULL, object_key TEXT NOT NULL, bytes BIGINT, sha256 TEXT,
  manifest JSONB NOT NULL, recipients JSONB NOT NULL,           -- age recipients (public keys only)
  status TEXT NOT NULL CHECK (status IN ('packing','verifying','verified','failed','expired','wiped')),
  retention_until TIMESTAMPTZ NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), verified_at TIMESTAMPTZ
);
CREATE TABLE p_app_tenants.idempotency (                        -- spec 014 conventions, 30 days
  caller TEXT NOT NULL, key TEXT NOT NULL, request_sha256 TEXT NOT NULL, response JSONB NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (caller, key)
);
CREATE TABLE p_app_tenants.revoked (instance_id TEXT PRIMARY KEY, caller TEXT NOT NULL, at TIMESTAMPTZ NOT NULL DEFAULT now());
```

No secret value lives in any of these rows (A-H01-7's proof extended to `p_app_tenants`).

## 2. Contracts

- `crates/contracts/apps` (T1, new): `trait AppCatalog { fn version(&self, app, v) -> Option<AppVersion>; fn
  latest(&self, app, track) -> Option<AppVersion>; fn tenancy(&self, app, v) -> Option<TenancySpec>; }`, slot
  `AppCatalogs`; `TenancySpec { sizes, default_size, variables, hosts, databases, isolation_min, platform_access,
  smoke, export, suspended_page, migrate }` with `serde(deny_unknown_fields)` and a validator returning JSON
  Pointers.
- `crates/contracts/platform-api` (T1): module `app_tenants` (`CreateInstance`, `Instance`, `InstanceState`,
  `UpgradeRequest`, `Rollout`, `Wave`, `ExportRef`, problems `slug_taken`, `quota_exceeded`, `no_eligible_target`,
  `export_required`); `openapi/app-tenants-v1.json` golden; `caller.rs`: `CallerIdentity.tenant: Option<String>`,
  `parse_caller_spiffe` accepts `…/<env>/tenant/<id>` (id `^tin_[0-9a-z]{26}$`).
- `crates/contracts/resources`: the `tenant-instance` `KindRegistration` (schema, `compile`, permissions,
  console component `app-tenants.instance`).
- Uses unchanged: `database-engine` (H14 logical databases, `dump`), `workspace-export`, `deploy::workload_target`.

## 3. Programs (H02)

| Program | Group | Steps |
|---|---|---|
| `app-tenants.create` | `tenant-lifecycle` | `admit` → `place` → `database` (child: H14 `databases.create_logical`) → `secrets` → `domains` → `release` → `deploy` (H10 `DeployRequests`, source `release`; waits for the deployment: pre-deploy `migrate` 15 min, rollout) → `smoke` → `active`; `on_fail`: undo created pieces |
| `app-tenants.upgrade` | `tenant-lifecycle` (Queue) | `release` → `deploy` (`DeployRequests`, auto-rollback = `downgrade_safe`) → `smoke` → `done`; `on_fail`: decision 12 |
| `app-tenants.suspend` | same (Queue) | `scale_zero` → `roles_nologin` → `routes_suspended` → `revoke_identity` → `suspended` |
| `app-tenants.resume` | same | `roles_login` → `routes_live` → `scale_up` → `wait_ready` → `restore_identity` → `active` |
| `app-tenants.export` | same | `dump_databases` → `archive_volumes` → `pack` → `upload` → `verify` → `exported` |
| `app-tenants.delete` | same (Supersede) | `export` (child unless a fresh verified one or `no_export`) → `destroy_processes` → `unbind_domains` → `drop_database` → `delete_secrets` → `revoke_identity` → `tombstone` |
| `app-tenants.rollout` | `app-rollout` per (app, env), Refuse a second | per wave: `select` → `start_children` (≤ `parallel`) → `WaitChildren` → `bake` (poll halt rules each minute) → next; semaphores `pause`, `resume`, `abort`; approval wait between waves when an H23 rule applies |
| `app-tenants.identity_renew` | schedule, daily | renew certificates past two-thirds of life |
| `app-tenants.exports_expire` | schedule, hourly | mark `expired`, wipe objects past retention (spec 019 wipe) |

Every step uses `cx.idempotency_key()`; every transition emits `app_tenant.*` / `app_rollout.*` with allow-listed
fields; user-started steps write `one_audit`.

## 4. Routes and auth

- Public listener: `HttpSurface::router()` under `/v1/app-tenants/…` with `Access::require` on the vendor or owner
  workspace and the tokens of spec decision 9 (with H23, scoped checks).
- Platform listener: `platform_router()` (capability `PlatformApi`), same handlers; `CallerIdentity` → vendor
  workspace via `app-tenants.callers` config; `Principal::System` with the caller and subject recorded in audit.
- Vendor event feed `GET …/events?after=<cursor>&wait=30`: reads `one_outbox`-backed events of the app (long-poll,
  bounded 500 events per page); the same events go to H36 webhooks.

## 5. Frontend

`packages/plugins/app-tenants`: app page tabs **Tenants** (live table via `useLiveQuery("app-tenants")`, filters,
bulk ring change) and **Rollouts** (wave timeline using `ProgramTimeline`), instance drawer (state, conditions,
hosts, version, export list), Install dialog on `/apps/<id>` (size, slug, target when the installer has one),
workspace page **Installed apps**. Destructive dialogs ask for the slug.

## 6. Tests

Unit: `TenancySpec` validator (every refusal), host pattern expansion and shortening, wave selection (property),
halt rules. Integration (real Postgres): create/upgrade/suspend/resume/export/delete on `workload-fake` + H14 fake
with crash injection at every boundary (H02 harness); permissions and projections; idempotency. Conformance:
`platform-conformance` core tier on `platform-fake` and on the real service. Sandbox: two instances on
`node-sandbox` with the H30 isolation probes; `kube-sandbox` namespace objects. Live (dev): A-H20-16.

## 7. Phases

1. Contracts (`apps`, `platform-api::app_tenants`, caller suffix) + `app_versions` + `p_app_tenants` + kind
   registration (A-H20-1, 2).
2. Create and delete with databases, secrets, domains, export (A-H20-3, 4, 9, 10, 11, 14).
3. Upgrade and rollouts (A-H20-5, 6, 7).
4. Suspend/resume, tenant-pinned identities (A-H20-8, 12).
5. Vendor API on the platform listener, fake, conformance, tag `platform-api-v1.1.0` (A-H20-13).
6. Console, CLI, MCP, docs (`docs/platform/apps.md` "Per-tenant apps"), Ever Ops manifest v2 and the dev demo
   (A-H20-15, 16).
