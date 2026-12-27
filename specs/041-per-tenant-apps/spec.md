# Spec H20: Per-tenant apps — one App, run globally or as one isolated instance per tenant

**Parents:** D-H0 ([H01](../022-resource-model/spec.md) §0; kind `tenant-instance`, manifest v2 `modes`),
[H02](../023-durable-programs/spec.md) (programs), [H03](../024-compute-targets/spec.md) (placement, rollout program),
[H06](../027-edge-domains-tls/spec.md) (generated, wildcard and custom domains), [H07](../028-kubernetes-targets/spec.md)
(apply mode, namespaces, `ever-app-<app>-<tenant>`), H10 (releases, release commands, rollback), [H14](../035-managed-databases/spec.md)
(logical databases, role kinds), H09 (generated values), H23 (permissions, approvals), [H30](../051-security-isolation/spec.md)
(isolation levels, trust domains), [architecture](../hosting/01-target-architecture.md) §1 and §13. One runs every Ever App
either globally (one service for every tenant) or per tenant.

---

## 1. What this adds

| Piece | Where |
|---|---|
| **App modes** `global` and `per_tenant` made real: the manifest v2 `tenancy` block, app versions and tracks | `crates/plugins/apps` (schema v2 `tenancy`, `p_apps.app_versions`); new contract `crates/contracts/apps` (`AppCatalog` slot) |
| **Tenant instances**: resource kind `tenant-instance` (H01), one isolated instance (processes, routes, database, secrets, volumes) per tenant | new plugin `app-tenants` (schema `p_app_tenants`) |
| **The tenant lifecycle API for app vendors**: create, get, list, update, upgrade, suspend, resume, export, delete | `app-tenants` routes on the public API (workspace vendors) and the mTLS platform listener (platform callers such as `ever-ops`); wire contract `crates/contracts/platform-api` (`app_tenants`, `openapi/app-tenants-v1.json`) |
| **Self-serve installs** of per-tenant apps from the catalogue by a workspace owner/admin | `app-tenants` + the `/apps` page of `apps` |
| **Rollouts across tenants**: rings, waves, canaries, bake times, halt rules | program `app-tenants.rollout` (H02) with `app-tenants.upgrade` children |
| **Per-tenant domains and databases** | H06 bindings; H14 logical databases with per-tenant role sets |
| **Tenant-pinned platform identities** for apps that call One's platform API per tenant | `platform-api` caller SAN suffix `/tenant/<id>`; caller CA |
| **Export before delete** in the spec 019 format | `crates/contracts/workspace-export` |
| **Ever Ops as the first per-tenant app** | Ever Ops' manifest v2 + the live dev demo (A-H20-16) |

## 2. User scenarios

1. **A vendor creates a tenant through the API (P1).** Global Ever Ops on dev calls `POST
   /v1/app-tenants/ever-ops/instances` over mTLS (caller `ever-ops`) with `{external_tenant_id: "acme", slug: "acme",
   size: "s"}` and an `Idempotency-Key`. One creates database `ever_ops_t_acme` with roles `owner/app/worker/ro`,
   generates per-tenant secrets, binds `one-ever-ops-acme.ever.app`, runs `ever-ops migrate` with the owner role, starts the
   processes and answers `active` with the instance's URLs; the vendor receives `app_tenant.active`. *Test:* e2e on
   `workload-fake` + the H14 fake engine; the live dev demo (A-H20-16).
2. **A workspace installs a per-tenant app (P1).** The admin of workspace `acme` opens `/apps/ever-ops`, clicks
   Install; the instance lives in `acme`'s project `apps`, is billed to `acme`, and `acme`'s members see it. A
   `member` is refused (403); a workspace over its install limit is refused (429). *Test:* e2e.
3. **Upgrade in waves (P1).** The vendor publishes `1.5.0` and starts a rollout: canary ring (2 tenants, bake 30 min),
   then 10 %, then everyone. A canary's migration fails: the rollout halts, that tenant keeps serving `1.4.2` with
   condition `UpgradeFailed{step: migrate}`, no other tenant is touched. *Test:* fake clock + fault injection.
4. **Suspend and resume (P1).** The vendor suspends `acme` (unpaid): processes stop, the database refuses the app's
   logins, every host answers 503 with the suspended page, process meters stop. Resume restores service in ≤ 2 min.
5. **Export and delete (P1).** Deleting `acme` first exports its database and volumes (tar → zstd → age, re-encrypted
   to `acme`'s age key), verifies the archive, then destroys. A delete without a verified export is refused unless the
   caller types the slug. *Test:* e2e with a corrupted chunk as control.
6. **Global apps are unchanged (P1).** Apps in `global` mode keep rendering to the GitOps repository exactly as
   spec 021 does. *Test:* the `apps` suite and the Acme Shop render fixture, unchanged.
7. **A tenant's custom domain (P2).** `acme` binds `agents.acme.com` to the `web` origin; it is verified by `acme`, gets
   a certificate (H06) and serves next to the generated host.
8. **A pinned tenant (P2).** A tenant pinned to `~1.4` is skipped by every rollout and listed as `pinned`.
9. **Tenants cannot reach each other (P2).** Two tenants on one node: tenant A's processes cannot open a connection to
   tenant B's processes or database. *Test:* H30 isolation probes with a same-tenant connection as control.

## 3. Decisions

### 3.1 Modes, ownership, and where each piece lives

1. **Two modes.** `global`: one deployment per app environment serving every tenant; it is ordinary H01 resources
   imported from the manifest (H01 decision 19), and Ever's own global apps keep GitOps mode into the GitOps repository
   (H07; architecture §13). `per_tenant`: one isolated **tenant instance** per tenant. A manifest's `modes` is a
   non-empty subset of both (Ever Ops declares both). The checks keep refusing `per_tenant` when the `app-tenants`
   plugin is disabled (fail closed, as Q21-15); enabling it lifts the refusal.
2. **New plugin `app-tenants`** (id = route prefix `/v1/app-tenants`; not `tenants`, which the provisioner uses on
   the platform listener). It depends on no plugin: it reads app versions through the `AppCatalog` slot of the new
   contract `crates/contracts/apps` (filled by `apps`), registers kind `tenant-instance` into `ResourceKinds` (H01),
   deploys only through H10's `DeployRequests` slot (H10 decision 23: no plugin starts pipelines another way), asks H14 for logical databases through `crates/contracts/database-engine`, H06
   for bindings through the `domains` slot, and packs exports with `workspace-export`.
3. **Where each app-hosting piece is decided:**

   | Piece | Where | Note |
   |---|---|---|
   | the manifest: components, `origins[]`, `variables[]` | H01 manifest v2 (`ever-app.json`; YAML accepted on input) with processes, routes named by origin, `tenancy` (decision 5) | one canonical manifest |
   | `database: {engine, version, roles, url_vars}` | manifest v2 `databases[]` with `roles` and `url_vars` (H14 role kinds) | |
   | namespaces `ever-app-<app>-<env>` / `ever-app-<app>-<tenant>` | global: H07 decision 10; per tenant: decision 14 (with an env suffix outside production) | |
   | the `k8s-apply` crate | H07 decision 1 | H07 owns it |
   | migration before the new ReplicaSet; a failed migration keeps the old pods | H10 pre-deploy release command per tenant; decision 12 | |
   | one database per tenant | decision 15: a per-app tenant pool instance, **never the fleet's shared Postgres** | a different security domain: tenant data never sits in the fleet's database; architecture §13 |
   | global deploys staff-only, two approvals on prod | H23 approval preset on the vendor workspace's protected production | approvals are H23's |
   | per-tenant install by a tenant owner/admin, plan limit | decisions 8–9, 25 | |
   | `one-<app>-<origin>-<tenant>.ever.app`, `web` drops its suffix | decision 16 | |
   | billing | time billing (spec 001 D18): machine time at cost and nodes under management (H24) | no separate hosting rate exists |
   | deployment and revision records | H01 releases + H10 deployments | one release model |
   | targets | any H03 target that meets the app's needs (nodes, pools, clusters), not only Kubernetes | D-H0 |
   | per-tenant Ever Ops "coming soon" | decision 26 | |

### 3.2 App versions and the tenancy block

4. **App versions are immutable.** `apps.publish` stores `p_apps.app_versions (app_id, version semver, manifest v2
   with every image resolved to a digest, track, compatibility, notes, published_by, published_at)`; an UPDATE/DELETE
   trigger raises. Tracks: `stable` (default), `beta`, `canary`; a tenant follows one track. `compatibility =
   {min_upgrade_from: semver, downgrade_safe: bool}`. `p_apps.apps` gains `vendor_workspace_id` (NULL = the
   installation's own apps, managed under `admin:apps`).
5. **The manifest v2 `tenancy` block** (required when `modes` contains `per_tenant`; unknown keys refused, every
   problem with its JSON Pointer):
   - `sizes`: name → per process `{cpu_millis, memory_mib, replicas}`; ≥ 1 size; `default_size`;
   - `variables[]`: `{name, scope: tenant|vendor, secret, required, generate (H09 generator), description}`;
     `tenant` values are set per instance or generated per instance; `vendor` values are set once on the vendor's
     tenancy project and referenced by every instance (Ever Ops' Stripe keys);
   - `hosts`: origin → pattern with `{app}`, `{tenant}`, `{env}` (decision 16);
   - `databases[].tenancy`: `database_per_tenant` (default) | `instance_per_tenant`;
   - `isolation_min`: `hardened` | `sandboxed` (default) | `vm` (H30 levels);
   - `platform_access`: `[]` (default) or a subset of `["provisioner", "inference"]` (decision 21);
   - `smoke[]`: `{origin, path, expect_status}` (default `GET /healthz` → 200 per origin);
   - `export`: `{databases: true, volumes: [names]}` (default everything data-bearing);
   - `suspended_page`: a static HTML file in the app's repository, ≤ 64 KiB;
   - `migrate`: the pre-deploy command and the role it runs with (`owner` by default).
6. **Tenant identity.** `slug` matches `^[a-z][a-z0-9-]{1,30}$`, unique per (app, app environment), never reused
   within 30 days of a delete. External ids are the vendor's opaque `[A-Za-z0-9._-]{1,64}` (the platform-api rule)
   and unique per (vendor, app); when the vendor sends none, the slug is the id.

### 3.3 Tenant instances

7. **An instance** = one `tenant-instance` resource (H01) + one row `p_app_tenants.instances` (plan §1). The kind's
   `compile` takes (app version manifest, tenant settings) → one Workload: the manifest's processes sized by the
   tenant's size, routes for the tenant's hosts, jobs, volumes; database URLs and secrets as references (H01
   decision 14). A release of the instance names the app version in `source`.
8. **Where the resource lives.** **External tenants** (vendor-managed): in the vendor workspace, project
   `<app>-tenants` (kind `app`, created when tenancy is enabled), environment = the app environment. **Workspace
   tenants** (self-serve installs): in the installing workspace, project `apps` (created on first install). The owner
   workspace of the resource is billed and holds the data. The vendor sees every instance of its app through
   `app-tenants` as an **allow-listed projection** (`id, slug, tenant_kind, version, track, ring, pinned, state,
   phase, created_at, updated_at`); never variables, secrets, logs, metrics or data of a workspace tenant.
9. **Who may do what.** Vendor workspace: `app-tenants:read`, `:create`, `:write` (upgrade, suspend, resume, size,
   ring, pin, domains, settings), `:delete`, `:manage` (rollouts, tenancy settings, placement). Installing workspace:
   `app-tenants:install` (not a member verb, so owners and admins by default), `:write` (pin
   within the vendor's supported range, size, custom domains), `:delete` (uninstall, export). A vendor may upgrade,
   suspend and resume workspace tenants of its app (the per-tenant contract the installer accepts on install) but
   never export or delete them. Platform callers act through `app-tenants.callers` config (`{"ever-ops": {"workspace":
   "<vendor ws>", "apps": ["ever-ops"]}}`); every call is audited with the caller and `x-caller-subject`. H23 bindings
   narrow all of this per project and environment.
10. **States:** `pending → provisioning → deploying → active`; `active → upgrading → active`; `active → suspending →
    suspended → resuming → active`; `exporting`; `deleting → deleted`; `failed` (sticky, with reason; `retry`
    re-enters the failed program). Programs `app-tenants.{create, upgrade, suspend, resume, export, delete}` share the
    exclusivity group `tenant-lifecycle` per instance (H02 decision 7): `upgrade` queues behind anything, `delete`
    supersedes `upgrade` and `suspend` at their next step boundary. Events `app_tenant.<state>`.
11. **Create steps:** `admit` (quotas decision 25, slug, idempotency) → `place` (decision 13) → `database` (H14
    logical database + role set; wait ready) → `secrets` (generate tenant values once, OS CSPRNG, H09) → `domains`
    (generated hosts and wildcard bindings, H06) → `release` (H01) → `deploy` (H10 `DeployRequests` with source
    `release`; H10's pipeline runs the manifest's `migrate` as its pre-deploy command, timeout 15 min, then the H03
    rollout) → `smoke` (decision 5) → `active`. Soft deadline 20 min, hard
    60 min. Compensation on failure before `active` removes only what this program created (H02 decision 10); the row
    stays `failed` with the step and reason.
12. **Upgrade = a new release** from version V deployed through `DeployRequests` (pre-deploy `migrate`, rollout), then
    `smoke`. A failed `migrate` leaves the previous release serving and no process of V running; the instance returns
    to `active` with condition `UpgradeFailed{step: migrate}`. H20 sets H10's automatic-rollback policy on each such
    deployment from V's `compatibility.downgrade_safe`: on when true; when false, a failure after a successful
    migration leaves the instance `degraded` and the program waits `NeedsHuman`.

### 3.4 Placement, isolation, databases, domains

13. **Placement policy** per app tenancy: an ordered list of targets the vendor workspace may use (its own or
    platform targets offered to it, H03 decision 6), a strategy `spread` (fewest instances, default) or `pack`, and
    `max_tenants_per_target` (default 50). A target is skipped when its capacity, capabilities (H03) or isolation
    level (H30) do not meet the app. Workspace tenants follow the vendor's policy on platform targets, or a target of
    the installing workspace when the installer picks one. **On the hosted installation, instances never go to the fleet
    trust domain (the fleet cluster)** (H30 trust domains; architecture §13), whoever the vendor is.
14. **Kubernetes:** one namespace per instance, `ever-app-<app>-<tenant>` in the production app environment and
    `ever-app-<app>-<tenant>-<env>` otherwise (≤ 63 characters, hash-shortened as H06 decision 12), with a
    ResourceQuota of the size × 1.5, a LimitRange, default-deny NetworkPolicy plus egress to DNS, the tenant's
    database and the internet (unless `egress: none`), `runtimeClassName` per H30, no service-account token (H07
    renders). **Nodes:** a network per instance `ever-t-<instance id>` and the H30 sandboxed runtime.
15. **Databases.** `database_per_tenant`: on first use per (app, app environment, target) One creates one H14
    `database` resource `<app>-tenant-pool` (dedicated mode, H14 decision 12) in the vendor's tenancy project; each
    tenant is an H14 logical database `<app>_t_<slug>` (H14 decision 14) with the manifest's role set
    (`<db>_<role>`, H14 role kinds and connection limits), `REVOKE CONNECT … FROM PUBLIC`, and its own generated
    passwords. A pool holds at most `max_tenants_per_target` databases; the next opens a new pool. `instance_per_tenant`
    (allowed per size) gives each tenant its own H14 resource. Backups: H15 policy per tenant database (default daily,
    14 days). Never the fleet's shared Postgres (H14 decision 12).
16. **Hosts.** Default pattern per origin: `<app>-<tenant>.<zone>` for `web`, `<app>-<origin>-<tenant>.<zone>`
    otherwise, zone = H06's production zone (`ever.app`) for the production app environment, the
    non-production zone (`ever.app`) otherwise, after the installation prefix (`one-`); labels ≤ 63 (H06 decision 12). A vendor may set a pattern under a
    verified wildcard pool domain (H06 decision 13), e.g. `{tenant}.ops.ever.co`. Tenants bind custom domains to an
    origin (H06 decision 15), verified by the tenant workspace (workspace tenants) or the vendor (external tenants).
    Released generated hosts stay reserved 30 days.
17. **Variables and secrets** use H09's resource scope on the instance; generated values are made once and never
    regenerated implicitly (H09); tenant secrets are write-only through the API; `vendor` variables are H09
    references to the vendor's tenancy project, so rotating one redeploys every instance (H09 redeploy-on-change).
18. **Isolation floor.** Placement is refused below `tenancy.isolation_min`; two instances never share a network, a
    database role, a volume, a secret or a platform identity.

### 3.5 Rollouts across tenants

19. **Rings and pins.** Each instance has `ring` ∈ `canary`, `early`, `general` (default) and an optional `pinned`
    semver range (`~1.4`). A rollout `(app, app environment, to_version, track)` selects instances on the track whose
    version is older and not pinned past it; pinned ones are reported `skipped: pinned`. Default waves:
    `[{ring: canary, parallel: 1, bake: 30m}, {ring: early, parallel: 5, bake: 1h}, {ring: general, percent: 10,
    parallel: 10, bake: 1h}, {ring: general, percent: 100, parallel: 20}]`; the vendor may pass its own (≤ 10 waves).
20. **Halt rules**, checked at every child end and every minute of a bake: any failure in the canary ring; failures in a
    wave > 10 % of it (at least 1); an upgraded instance turning `degraded` during its bake; an H16 5xx ratio above 2 %
    for 5 min on an upgraded instance (when H16 metrics exist). On halt: status `halted` with the reason (event
    `app_tenant.rollout_halted`), no new wave, failed instances handled by decision 12. `pause`, `resume` and `abort`
    are semaphores (H02 decision 5); `abort` rolls back upgraded instances only where `downgrade_safe`. An H23 approval
    may be required between waves for protected app environments. Program `app-tenants.rollout` with
    `app-tenants.upgrade` children (H02 decision 6).
21. **Tenant-pinned platform identities.** When `platform_access` is set, each instance gets a 30-day caller
    certificate from the existing caller CA with SAN `spiffe://<trust domain>/caller/<caller>/<env>/tenant/<instance
    id>`, delivered as a secret file (H30 host secret rules), renewed at two-thirds of life by a schedule. `caller.rs`
    accepts the optional `/tenant/<id>` suffix; a pinned identity may address only provisioner and inference tenant
    `<instance id>` (spec 014's `(caller, tenant_id)`) and answers 404 for any other; suspend and delete add the
    instance to the caller's deny list (`app-tenants.revoked`, checked by the platform listener). The global app keeps
    its unpinned, staff-issued caller certificate.

### 3.6 Suspend, export, delete, quotas

22. **Suspend:** apply replicas 0, `ALTER ROLE … NOLOGIN` for every tenant role except the backup role, routes switch
    to the `suspended_page` (or a default "temporarily unavailable" page) with status 503 and `Retry-After: 3600`,
    platform identity denied. Data, domains, backups and the database keep running (their workload and storage time is
    billed, spec 001 D18). **Resume** reverses the steps; target ≤ 2 min.
23. **Export:** per database a custom-format dump with the owner role through H14's `dump` operation, volumes through
    H13's archive, and `manifest.json` (app, version, tenant, slug, schema version, checksums), packed by
    `workspace-export::pack` (tar → zstd → age) into the installation's archive storage (`storage-s3`), recipients =
    One's archive key plus an optional tenant age recipient (`reencrypt` for hand-over, spec 019). One verifies the
    archive itself (`verify`) before emitting `app_tenant.exported`; the download is a presigned URL valid 1 hour;
    retention 30 days (7–180). `create --from-export <id>` restores into a new instance.
24. **Delete:** step 1 is an export (decision 23) unless a verified export younger than 24 h exists or the caller
    passes `no_export` with the typed slug (audited, H01 decision 11); then destroy processes and routes, unbind
    domains, drop the logical database and roles, delete secrets, revoke the identity; the row becomes `deleted` and
    keeps the export id. External tenants are deleted by the vendor (`:delete`); workspace tenants only by their own
    workspace. Bulk deletes (> 5 instances per hour per app) in a protected app environment need an H23 approval.
25. **Quotas and rates:** per app `max_tenants` (default 1,000, vendor setting); per target decision 13; per installing
    workspace 20 per-tenant installs (H24 plans may change it); tenant creation 60 per hour per app (burst 10), 429
    `{scope: app}` past it.

### 3.7 Ever Ops first, and the vendored contract

26. **Ever Ops per tenant.** Its manifest is v2 with `modes: ["global", "per_tenant"]` and a `tenancy` block: processes
    `api` (roles `api,hooks`), `worker` (`worker`), `web` (SolidStart); origins `web` and `hooks`; database roles
    `owner/app/worker/ro` → `EVER_OPS_MIGRATE_DATABASE_URL`, `EVER_OPS_DATABASE_URL`, `EVER_OPS_WORKER_DATABASE_URL`,
    `EVER_OPS_RO_DATABASE_URL`; `migrate: {command: ["ever-ops", "migrate"], role: owner}`; `platform_access:
    ["provisioner", "inference"]` so each agency instance provisions agent machines under its own provisioner tenant;
    `EVER_OPS_STORAGE=fs` on a 10 GiB volume. Global Ever Ops stays on the fleet cluster in GitOps mode. On the hosted
    catalogue, per-tenant Ever Ops is installable on dev and stage and shows **coming soon** on prod until staff enable
    it there.
27. **The vendor API is part of the platform contract.** Wire types in `crates/contracts/platform-api::app_tenants`,
    the document `openapi/app-tenants-v1.json` (golden), client methods in `crates/platform-client`, in-memory routes
    in `crates/platform-fake`, core-tier cases in `crates/platform-conformance`. It follows spec 014's conventions
    (`Idempotency-Key` on every mutation, 30-day replay, `409 idempotency_mismatch`, problem+json with `code`,
    `retryable`, `scope`; check order auth → caller → body → idempotency → app (404) → quota (429)). It ships at tag
    **`platform-api-v1.1.0`** so Ever Ops vendors it byte-identical (Ever Ops' `VENDORED.md` rule).

### 3.8 Surfaces (constitution IX)

28. **Actions:** `app_tenants.create|get|list|update|upgrade|suspend|resume|export|delete|retry|install|uninstall`,
    `app_tenants.rollouts.start|get|list|pause|resume|abort`, `app_tenants.settings.get|put`, `apps.publish`,
    `apps.versions`. **REST:** `/v1/app-tenants/{app}/instances` (GET, POST), `…/instances/{slug}` (GET, PATCH, DELETE),
    `…/instances/{slug}:upgrade|:suspend|:resume|:export|:retry`, `/v1/app-tenants/{app}/rollouts[/{id}]`,
    `…/rollouts/{id}:pause|:resume|:abort`, `/v1/app-tenants/{app}/settings`, `/v1/app-tenants/installed`,
    `/v1/app-tenants/{app}/events?after=` (the vendor's event feed); the same paths on the platform listener.
    **CLI:** `ever-one app-tenants list|get|create|update|upgrade|suspend|resume|export|delete|install|uninstall`,
    `ever-one app-tenants rollout start|status|pause|resume|abort`, `ever-one apps publish <manifest>`. **MCP** tools
    for each (`destructiveHint` on suspend, delete, abort). **Console:** app page tabs Tenants (table, filters by
    state/version/ring) and Rollouts (wave timeline), Install on `/apps/<id>`, the workspace's Installed apps page.
29. **Real time:** topic `app-tenants` for the vendor and the owner workspace, fields `id, app_id, slug, state, phase,
    version, ring, updated_at` (allow-listed).

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/apps` | T1 | new: `AppCatalog` slot (`version`, `latest(track)`, `tenancy`), `TenancySpec` types and validator |
| `crates/contracts/platform-api` | T1 | `app_tenants` wire types, `openapi/app-tenants-v1.json`; `caller.rs` tenant suffix |
| `crates/plugins/apps` | T4 | schema v2 `tenancy`, `app_versions`, `vendor_workspace_id`, `apps.publish|versions`, Install button data |
| `crates/plugins/app-tenants` | T4 | new: kind `tenant-instance`, programs, REST + platform routes, events feed, schedules |
| `crates/platform-{client,fake,conformance}` | T2 | vendor API client, fake, core-tier cases |
| `crates/server` | T5 | composition, feature `plugin-app-tenants`; platform listener deny-list check |
| `packages/plugins/app-tenants` | — | Tenants and Rollouts tabs, Installed apps page |

## 5. Acceptance criteria

- **A-H20-1** Spec 021's tests and the Acme Shop render fixture pass unchanged; `per_tenant` is refused with the plugin
  off and accepted with it on (both asserted).
- **A-H20-2** Every `tenancy` refusal (no default size, `url_vars` naming an unknown role, a secret variable with a
  default, a host pattern without `{tenant}`, two origins with one pattern) names its JSON Pointer.
- **A-H20-3** Create on `workload-fake` + the H14 fake: one logical database, the four roles with their limits,
  `REVOKE CONNECT` present; a kill at every step boundary yields each external effect once; generated secrets are
  identical after a retried `secrets` step.
- **A-H20-4** A member's install → 403, an admin's → 201, another workspace → 404; the vendor projection of a workspace
  tenant carries none of a planted variable, secret or log line (the full resource view as control).
- **A-H20-5** Rollout property test (random failures and arrivals): no wave starts after a halt; pinned instances are
  never upgraded; pause → resume continues at the same wave; a canary failure halts before the next wave.
- **A-H20-6** A failing `migrate` leaves the previous release's processes untouched (fake call log) and halts the rollout.
- **A-H20-7** Post-migration failure rolls back with `downgrade_safe: true` and waits `NeedsHuman` without it.
- **A-H20-8** Suspend: replicas 0, roles `NOLOGIN`, 503 with `Retry-After`; process meter events stop while suspended
  (a running instance emits them, control); resume ≤ 2 min on `node-sandbox`.
- **A-H20-9** An export verifies with `workspace-export::verify`; a corrupted chunk fails; `create --from-export`
  restores row counts; the hand-over copy decrypts with the tenant key only.
- **A-H20-10** Delete without a verified export or the typed slug is refused; the audit row of a delete names the export.
- **A-H20-11** Cross-tenant isolation on one node and one cluster: TCP to the other tenant's process and a login with
  the other tenant's role both fail (same-tenant as control).
- **A-H20-12** A pinned caller certificate addressing another provisioner tenant → 404; spec 014's conformance suite
  passes unchanged for unpinned callers; a denied instance's certificate → 403.
- **A-H20-13** `app-tenants-v1.json` golden is current; `platform-fake` passes the core tier; an idempotent replay
  returns the same instance, a changed body → 409.
- **A-H20-14** Placement refuses a target below `isolation_min` and the fleet trust domain for every customer workspace
  (the staff workspace's GitOps target for a global app as control); `max_tenants_per_target` opens a second pool.
- **A-H20-15** Every action is reachable on REST, CLI and MCP (surface-parity test).
- **A-H20-16** Live (dev): global Ever Ops creates two tenant instances through the vendor API; each
  answers `/healthz` 200 on its host; a rollout upgrades both; one is exported and deleted.

## 6. Not in this spec

Third-party app publishers and catalogue review (later); billing a vendor's end customers (the vendor's job; a settlement
seam); moving an instance with its data to another target (H13/H14 move, then this spec's placement);
autoscaling per tenant (H07 HPA, later per-tenant sizes); service discovery between apps (H26, H09 references);
one-click third-party services (H22: a `service` has no vendor and no upgrades pushed by one); GitOps-mode tenant
instances (instances are apply mode or node targets; H07 GitOps is for global apps); approval rule semantics (H23);
isolation mechanisms (H30); meters and prices (H24).

## 7. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H20-1 | Where tenant instances of Ever's own apps run on the hosted installation | Platform targets in the customer trust domain (rented capacity, H30 `sandboxed`); never the fleet cluster; a dedicated customer cluster only with staff approval. |
| Q-H20-2 | Per-tenant database strategy | A logical database per tenant in a per-app pool instance of ≤ 50 tenants on the tenant capacity; `instance_per_tenant` per size; never the fleet's shared Postgres. |
| Q-H20-3 | Per-tenant Ever Ops on the hosted installation | Installable on dev and stage; on prod the card says "coming soon". |
| Q-H20-4 | Customers' SaaS as vendors on the hosted installation | Off until staff open it (`app-tenants.vendor_workspaces`, default: the staff workspace only); on for self-hosters. |
| Q-H20-5 | Export retention | 30 days (7–180). |
| Q-H20-6 | Default generated host shape | `one-<app>-<origin>-<tenant>.ever.app`, `web` without suffix. |
| Q-H20-7 | Who pays for an instance | The workspace that owns the resource: machine time and nodes under management by time (spec 013, H24); never a cut of the vendor's revenue. |
| Q-H20-8 | Halt thresholds | As decision 20 says. |
| Q-H20-9 | A vendor's rights over a workspace tenant's data | It may neither delete nor export it; it may upgrade, suspend and resume the instance. |

## 8. Constitution check

I (a plugin; meets `apps`, `resources`, `databases`, `domains` through contracts; fakes for every seam) ✓ · II (no new
third-party dependency) ✓ · III (manifests hold digests and names; secrets by reference; export before delete; no
lock-in: `eject` a tenant to plain resources is `uninstall --keep-resources`) ✓ · IV (topic with allow-listed fields;
programs live) ✓ · V (tenant list on 10,000 instances within the list budget) ✓ · VI (this spec) ✓ ·
VII (A-H20-1…16 with controls; real Postgres) ✓ · VIII (optional plugin; self-host without it unchanged) ✓ · IX (§3.8) ✓
· X (global apps unchanged) ✓ · XII (catalogue says "coming soon" where a mode is
not live) ✓ · XIII (D-H0) ✓.
