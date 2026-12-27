# Spec H14: Managed databases — engines, roles, exposure, pooling, upgrades, and the licence policy

**Parents:** [H01](../022-resource-model/spec.md) (kind `database`, manifest v2 `databases[]`, export before destroy),
[H03](../024-compute-targets/spec.md) (placement, `exec`), [H05](../026-node-runtime/spec.md),
[H06](../027-edge-domains-tls/spec.md) (L4 routes, certificates), [H07](../028-kubernetes-targets/spec.md) decision 19
(operators used, never installed, on BYO clusters), [H09](../030-config-secrets/spec.md) decisions 8, 14, 23 (outputs,
generators, redeploy), [H13](../034-volumes-storage/spec.md), [target
architecture](../hosting/01-target-architecture.md) §8, §9, §13.

---

## 1. What this adds

Spec 021 renders one Postgres database per fleet app onto the shared CNPG cluster, with roles made by hand. H14 creates
databases of many engines for any workspace, on a server or a cluster:

| Piece | Where |
|---|---|
| **The `database-engine` contract**: what an engine driver provides (workload fragment, roles, rotation, config, extensions, TLS, pooling, health, metrics, backup methods, upgrades, licence) | new T1 crate `crates/contracts/database-engine` (`ever-one-database-engine-api`), registry `EngineDrivers` |
| **The `databases` plugin**: the `database` kind, roles, logical databases, exposure, operations, programs | new plugin `crates/plugins/databases`, schema `p_databases` |
| **Engine drivers** (one plugin per family) and a fake | `db-postgres`, `db-mysql` (MySQL, MariaDB), `db-valkey` (Valkey, Redis ≥ 8, KeyDB, Dragonfly), `db-mongo` (FerretDB, MongoDB), `db-clickhouse`, `db-libsql`, `db-fake` |
| **The operated-software licence policy** (architecture §9), shared with H22 | new T1 crate `crates/contracts/licences` |
| **The engine catalogue**: engines, versions, flavours, images by digest, EOL dates, licences | `crates/plugins/db-*/catalog.toml`, served at `GET /v1/databases/engines` |
| API, CLI (`ever-one db …`), MCP, console pages | `databases` plugin halves |

## 2. User scenarios

1. **Postgres next to an app (P1).** In `shop/production` a user adds `main` (PostgreSQL 18, flavour `vector`, 1 vCPU,
   1 GiB, 10 GiB) on node `fra-1` and links it to `web`, which gets `DATABASE_URL`. *Test:* `node-sandbox`: `running`
   in < 90 s; `web` connects as `app`; the release holds a secret reference, never the URL.
2. **Ever Ops' four roles (P1).** The manifest's `owner`, `app`, `worker`, `ro` map to Ever Ops' three URL variables and
   `EVER_OPS_RO_DATABASE_URL`. *Test:* owner may DDL, app/worker DML only, ro SELECT only; connection limits hold.
3. **Rotate under traffic (P1).** `ever-one db rotate main --role app` at 200 req/s. *Test:* zero authentication
   failures; the old login is disabled at the end.
4. **Expose to a BI tool (P1).** Exposed to `203.0.113.0/24` as
   `postgresql://…@main-shop.one-db.ever.app:10432/main?sslmode=verify-full`. *Test:* works from an allowed address;
   fails from another one and without TLS.
5. **A licence-restricted engine (P1).** MongoDB on Ever-managed capacity is refused with the MongoDB-compatible
   engine offered instead; on the user's own server it is allowed after a licence acknowledgement. *Test:* matrix.
6. **Valkey and ClickHouse (P2).** Created with defaults, linked as `REDIS_URL` and `CLICKHOUSE_URL`. *Test:*
   conformance suite per driver.
7. **Major upgrade 17 → 18 (P2).** The plan shows pre-checks, the proven backup it relies on, the expected downtime and
   the rollback path; it runs in the maintenance window. *Test:* seeded data, counts equal after.
8. **Postgres on Kubernetes (P2).** The same resource on an attached cluster becomes a CloudNativePG `Cluster` with
   managed roles and a `Pooler`. *Test:* `kube-sandbox`.

## 3. Decisions

### 3.1 Ownership and the contract

1. **`databases` owns the `database` kind** (H01 decision 1) and its programs. Drivers are separate plugins in
   `EngineDrivers`; `databases` depends on no driver and no driver on it (constitution I). `db-fake` is the second
   provider of every verb.
2. **`DatabaseEngine` verbs** are pure functions over data; none opens a connection from One: `catalog`, `licence`,
   `compile → WorkloadFragment` (processes, volumes, config files, probes, ports), `render_kubernetes` (through H07's
   `k8s-render` extension functions), `bootstrap_ops`, `role_ops(diff)`, `rotate_ops(role, slot)`, `config_plan(diff)
   → (ops, reload | restart)`, `extension_ops`, `tls_ops`, `health_check`, `metric_probe`, `connection_urls`,
   `backup_methods` (H15 runs them), `upgrade_plan(from, to)`, `disk_guard_ops`. An op is data (`Sql { statements,
   as }` or `Cli { argv }`) executed **inside the database process** through the target's `exec` (H03 decision 1), the
   platform credential passed as an exec environment reference, never in argv. This works on nodes behind NAT and on
   clusters without exposing the database to One.
3. **Programs** (H02, exclusivity group `resource-lifecycle`): `databases.provision`, `databases.reconcile` (H02
   decision 11), `databases.rotate`, `databases.upgrade`, `databases.move`, `databases.reset`,
   `databases.ephemeral_credential`.

### 3.2 Engines, versions, flavours

4. **The catalogue** is a file per driver (`catalog.toml`: versions with major, patch, image digest, `eol`; flavours;
   SPDX licence; default sizes). A weekly `databases.catalog_check` raises a staff event when upstream ships a newer
   patch; the catalogue changes by pull request; images are mirrored into the built-in registry (H11) and signed (spec
   020). Seed:

| Engine | Driver | Versions (seed) | Default | Licence → class | Managed capacity |
|---|---|---|---|---|---|
| `postgres` — flavours `standard`, `postgis`, `vector`, `timescale` (Apache-2.0 edition), `full` (Ever-built, ~50 curated extensions), `documentdb` (internal, for `ferretdb`) | `db-postgres` | 15, 16, 17, 18 | 18 | PostgreSQL → permissive (PostGIS GPL-2.0 → copyleft) | yes |
| `mysql` | `db-mysql` | 8.4 LTS, newest 9.x LTS | newest LTS | GPL-2.0 → copyleft | yes |
| `mariadb` | `db-mysql` | 10.11, 11.4, 11.8 (LTS) | 11.8 | GPL-2.0 → copyleft | yes |
| `valkey` (Redis-compatible) | `db-valkey` | 8.1, 9.0 | 9.0 | BSD-3-Clause → permissive | yes |
| `redis` (≥ 8, AGPL-3.0 election, unmodified upstream) | `db-valkey` | 8.x | — | AGPL-3.0 → network-copyleft | yes |
| `keydb` | `db-valkey` | 6.3 | — | BSD-3-Clause → permissive | yes |
| `dragonfly` | `db-valkey` | current | — | BUSL-1.1 → service-restricted | **no** |
| `ferretdb` (MongoDB wire protocol on PostgreSQL + DocumentDB) | `db-mongo` | 2.x | — | Apache-2.0 (+ MIT extension) → permissive | yes |
| `mongodb` | `db-mongo` | current and previous major | — | SSPL-1.0 → service-restricted | **no** |
| `clickhouse` | `db-clickhouse` | the three newest LTS (`yy.3`, `yy.8`) | newest LTS | Apache-2.0 → permissive | yes |
| `libsql` (SQLite-compatible server) | `db-libsql` | 0.24 | — | MIT → permissive | yes |

5. **Versions:** new instances only of non-EOL majors; events at 90/30/7 days before EOL; never force-upgraded
   (Q-H14-7). The `full` flavour lists each extension and its licence (seed: pgvector, pgvectorscale, PostGIS,
   pgRouting, h3, pg_cron, pg_partman, pgaudit, pg_repack, hypopg, pg_hint_plan, orafce, pg_ivm, pgtap, pg_squeeze,
   wal2json, rum, pg_uuidv7, pgjwt, pgsql-http, plpgsql_check, TimescaleDB Apache-2.0 edition, contrib); its SBOM is the
   proof.
6. **SQLite is not an engine:** a volume (H13) marked `content: sqlite` gets H15's online SQLite backup. MongoDB on
   own targets starts as a single-node replica set (`rs.initiate`) so transactions and change streams work.
7. **Custom images** (`image_override`) only on the workspace's own targets, after a probe (`postgres --version` major
   equals the declared one, etc.); Ever-managed capacity runs catalogue images only (signed, scanned by H30).

### 3.3 The operated-software licence policy (architecture §9; Q-H14-1)

8. **Classes** (`crates/contracts/licences`, used by H14 and H22): `permissive` (MIT, Apache-2.0, BSD, ISC,
   PostgreSQL, Zlib), `copyleft` (GPL, LGPL, MPL), `network-copyleft` (AGPL), `service-restricted` (SSPL, BUSL/BSL,
   RSAL, ELv2, Commons Clause, FSL, SUL, Timescale License, CSL, and any `LicenseRef-*` not on the allow-list).
   Unknown licences are `service-restricted` (fail closed).
9. **The rule, in placement validation (H03 decision 9):** `service-restricted` engines, flavours and images are never
   placed on platform targets (problem `licence_restricted_on_managed_capacity`, naming the permissive alternative);
   on the workspace's own targets they are allowed after a per-workspace acknowledgement (`licence_acks`: who, when,
   SPDX id). `network-copyleft` is allowed anywhere only with an unmodified upstream image digest; `copyleft` and
   `permissive` everywhere. Every database page and catalogue entry shows the licence and class.

### 3.4 Placement

10. **On nodes** a database is a resource of its own on the environment network (H05): the catalogue image, an H13
    volume for data, read-only config files, `restart: always`, `recreate` rollouts (never two engines on one volume),
    engine probes (`pg_isready`, `mysqladmin ping`, `PING`, `/ping`, `/health`), limits, and the pooler (§3.8) as a
    further process. Backups are one-shot runs of the same image (H15), not a resident sidecar.
11. **On Kubernetes** (H07 applies): PostgreSQL (and `ferretdb`'s backend) is a **CloudNativePG** `Cluster`
    (`instances: 1`; H29 adds standbys), `managed.roles` with password Secrets, a `Database` per logical database, a
    `Pooler` per pool mode, `enableSuperuserAccess: false`. The target must report `operators: cloudnative-pg >= 1.26`
    (H07 discovers it; H28 installs it on clusters it creates; One never installs it on a BYO cluster), else placement
    is refused naming the operator. Other engines are `StatefulSet`s (1 replica, PVC, headless Service, PDB).
12. **Two Postgres modes:** `dedicated` (default: an instance per resource) and `attach` (a logical database plus
    roles inside an existing CNPG cluster the target declares attachable). **A cluster labelled
    `ever.fleet-shared=true` (the fleet's `pg`) accepts `attach` only from the staff platform workspace through a GitOps
    target**, as spec 021 does for Ever's apps; customer workspaces never reach it.
13. **Attach on the fleet** replaces spec 021's hand steps: the GitOps render (H07) writes
    `apps/databases/database-<id>-<env>.json` plus one JSON 6902 patch per role,
    `apps/databases/roles-<id>-<env>-<role>.patch.json` (`op: add`, `path: /spec/managed/roles/-`, `connectionLimit`,
    `passwordSecret`), and writes the password to OpenBao (`kv/ever-one/db-roles/<id>-<env>-<role>`) through
    `secrets-openbao`. The `databases` ArgoCD Application stays manual-sync; an operator syncs it after the
    backups-first check. One never writes `Cluster/pg` directly.
14. **Logical databases:** an instance may hold several (`databases[]`), each with its own role set (H20's per-tenant
    databases). Default: one, named after the resource.

### 3.5 Credentials, roles, rotation

15. **Role kinds:** `owner` (DDL, owns the schema), `app` (DML), `worker` (DML, own limit), `ro` (read-only), `custom`
    (explicit grants). The platform keeps an `admin` credential (superuser on dedicated instances), **never revealed on
    Ever-managed capacity**, revealable to admins (audited) on own targets (Q-H14-4). Defaults on dedicated Postgres:
    `REVOKE CONNECT ON DATABASE … FROM PUBLIC`, `scram-sha-256` only, limits owner 5 / app 20 / worker 10 / ro 5,
    `statement_timeout` 60 s for app and ro.
16. **Names and slots.** Roles are instance-wide in Postgres, so every role is `<database>_<role>` (spec 021's rule
    that names derive from the app id; H20's per-tenant names). Where the engine has no dual passwords there are two
    logins per role: Postgres group `<database>_<role>` (NOLOGIN, holds grants) with logins `…_a` / `…_b` (`ALTER ROLE
    … SET role = '<group>'`, so objects belong to the group); MariaDB and ClickHouse the same with engine roles. MySQL
    uses dual passwords (`RETAIN CURRENT PASSWORD` → `DISCARD OLD PASSWORD`); Valkey ACL users hold two passwords during
    rotation; libSQL rotates its JWT key (read-only tokens carry `a: ro`).
17. **Passwords** are H09 generated values (`password`, 40 alphanumeric characters: nothing to URL-encode), stored
    in the workspace's secrets backend (`secrets-ever` default) as `db/<resource>/<role>`; releases, events, program
    state and logs hold references only.
18. **`databases.rotate`:** `write_inactive_slot` → `store_secret_version` → `redeploy_consumers` (every resource
    referencing the role is redeployed through H10, **whatever its H09 `config_change` policy**: a rotation is a forced
    change) → `wait_consumers` (all `running`; a failed consumer makes the program wait as `NeedsHuman` and the old login
    stays enabled) → `wait_drain` (no session on the old login, or 15 min) → `disable_old` → `done`. Optional schedule
    per role (`rotation_days`, default off; the console suggests 90).
19. **Outputs** (H09 decision 8 names): `host`, `port`, `database`, `user`, `password`, `url`, `url_pooled` for the
    default role `app`, and `<role>_url` per role; H14 adds `<role>_url_pooled`, `<role>_url_session`, `<role>_user`,
    `<role>_password`, `url_public`, `ca_cert`. **Linking** injects `DATABASE_URL`, `REDIS_URL`, `MONGODB_URL`,
    `CLICKHOUSE_URL` or `LIBSQL_URL` for `app`. The database's `url_vars` adds one variable per named role: an object
    whose keys are role names and whose values are variable names, so `{ "worker": "WORKER_DATABASE_URL" }` gives a
    linked resource the `worker` role's URL in `WORKER_DATABASE_URL`.
20. **People connect with ephemeral credentials:** `databases.credentials.ephemeral` creates a temporary login
    (`tmp_<account>_<ulid>`, `VALID UNTIL now() + 1 h`; member of `ro`, or of `app` with `write`, which needs
    `databases:write`; Valkey: an ACL user the program removes). H18's `ever-one db shell` and port-forward use it.
    `credentials.reveal` (`databases:reveal`) is separate and audited.

### 3.6 Networking and TLS

21. **Internal access** by process name on the environment network and `<resource>.<env>.internal` (H26); on Kubernetes
    the Service name. TLS is available internally and required publicly.
22. **Public exposure** is an H06 L4 route (node port from the node's range, `tls: passthrough`, `ip_allow[]`) to the
    engine's TLS listener; on Kubernetes a `LoadBalancer` Service with `loadBalancerSourceRanges` (NodePort without a
    load balancer). **Plaintext public exposure is impossible.** `ip_allow` must be non-empty; `0.0.0.0/0` must be
    typed and warns. Postgres `pg_hba` accepts only `hostssl` from the edge forwarder's address and `host` from the
    environment subnet; MySQL/MariaDB set `require_secure_transport=ON` while exposed; Valkey and ClickHouse use their
    TLS ports; libSQL is exposed as an H06 HTTP route. H18's `ever-one db shell` (decision 20) is the recommended
    alternative.
23. **Certificates:** `public` (default) — a publicly trusted certificate for `<resource>-<project>.db.<zone>` by
    DNS-01 through H06 (a `certificates[]` entry with `deliver_to { process, path }`; the agent mounts it on tmpfs and
    the driver reloads without a restart: `pg_reload_conf()`, `ALTER INSTANCE RELOAD TLS`, `CONFIG SET tls-cert-file`);
    `private` — a per-workspace database CA (sealed key; 10-year CA, 90-day leaves renewed at two-thirds), downloadable
    for `sslrootcert`. Installs without DNS-01 use `private`.

### 3.7 Configuration, extensions, init

24. **Parameters** are validated against a per-engine schema (`params.toml`: type, range or enum, `reload`/`restart`,
    `managed`, `forbidden`). Forbidden: paths, listen addresses, `ssl_*`, `hba_file`, `archive_*` (H29),
    `shared_preload_libraries` (through extensions). Managed defaults follow memory (Postgres `shared_buffers` 25 %,
    `effective_cache_size` 75 %, `max_connections` 100, `log_min_duration_statement` 1 s, `pg_stat_statements` on).
    Restarts wait for the maintenance window unless "apply now".
25. **Extensions** per logical database through `extension_ops` (`CREATE EXTENSION` as admin, so `owner` needs no
    superuser), from the flavour's list; a preload extension (pg_cron, pgaudit, timescaledb) joins
    `shared_preload_libraries` and plans a restart; `ALTER EXTENSION … UPDATE` after upgrades.
26. **Init SQL** (≤ 256 KiB, secret-scanned) runs once at creation as `owner`.

### 3.8 Connection pooling

27. **Postgres:** PgBouncer (ISC, operated) as a process of the resource (CloudNativePG `Pooler` on Kubernetes),
    `auth_query` through a `SECURITY DEFINER` function owned by `ever_pooler`. `transaction` mode for app, worker, ro;
    `session` for owner, because advisory-lock migrations break under transaction pooling.
    `max_client_conn` 1000, `default_pool_size` 20. Off by default (Q-H14-10). Other engines need none in v1.

### 3.9 Health, metrics, logs (hooks for H16)

28. **`MetricProbe` per engine** (H16 decision 15): a read-only monitoring credential (`ever_monitor` with
    `pg_monitor` on Postgres; equivalents elsewhere) and the statements or commands that yield H16's catalogue series
    (`db_connections`, `db_connections_max`, `db_cache_hit_ratio`, `db_tps`, `db_size_bytes`, `db_deadlocks_total`,
    `kv_memory_bytes`, `kv_ops_rate`, `kv_hit_ratio`, `kv_evictions_rate`); H14 adds `db_slow_queries_total`. The agent
    (or the in-cluster agent) runs it every 30 s; no separate metrics process is deployed. Disk use comes from H13's
    `volume_used_bytes`. Engine logs and the slow-query log go to `logs` (H16).
29. **Conditions:** `ConnectionsHigh` (> 80 % of max for 5 min), `DiskPressure` (> 85 %), `DiskFull` (> 95 %: Postgres
    turns `default_transaction_read_only = on`, MySQL/MariaDB `super_read_only`, reversed below 90 %; opt-out per
    database), `CertificateExpiring`, `VersionEol`. **Events** (H17's `databases` category): `database.down`,
    `database.up`, `database.credentials_rotated`, `database.upgrade_failed`, `database.upgrade_succeeded`, and from
    this spec `database.read_only` (disk guard on/off) and `database.version_eol`; fields never carry credentials.

### 3.10 Operations

30. **Start, stop, restart, resize** (CPU/memory: restart; storage: H13 grow), **flush** (Valkey family `FLUSHALL
    ASYNC`), **reset** (re-initialise empty; typed name), **move** (proven backup → stop writes → final backup → restore
    at the new placement (H15) → re-point outputs (H09) → old instance kept stopped 24 h), **clone** (restore the newest
    verified backup into a new resource), **delete** (H01 tombstone 7 days; H15 final backup kept 30 days).
31. **Backups-first gate:** major upgrade, reset, flush, move and purge call H15's `BackupProofs::prove(resource,
    24 h)`; without a proof they take a backup and wait for its verification, or stop. A typed override
    (`--no-backup <name>`) exists only on non-protected environments and is audited.

### 3.11 Upgrades

32. **Minor:** digest bump and restart in the database's maintenance window (H01's `MaintenanceWindow`, decision 28;
    default Sunday 02:00 UTC for 120 minutes, the same default as H29 decision 31; waited for through H02's window
    gate, decision 9a), on by default after a proven backup (`auto_minor`, Q-H14-6).
33. **Major (`databases.upgrade`):** `pre_check` (Postgres `pg_upgrade --check` with an Ever-built upgrade image
    carrying both majors, extension availability, collation versions; MySQL `util.checkForServerUpgrade`, LTS to LTS
    only) → `prove_backup` → `window` → `upgrade` (Postgres `pg_upgrade --link`, on Kubernetes CloudNativePG's
    declarative major upgrade; MySQL/MariaDB in place with the server's upgrade step; Valkey family, ClickHouse,
    libSQL, FerretDB image swap) → `post` (`ALTER EXTENSION … UPDATE`, `vacuumdb --analyze-in-stages`, reindex of
    indexes on changed collations) → `verify`. Method `dump-restore` (new instance, restore, re-point, old kept 7 days)
    works for every engine and is the rollback path. Low-downtime upgrades with replicas are H29.

### 3.12 Surfaces (constitution IX)

34. **Actions** (`databases.*`): `create`, `update`, `delete`, `start`, `stop`, `restart`, `resize`, `expose`,
    `unexpose`, `roles.create|update|delete`, `rotate`, `extensions.enable|disable`, `upgrade.plan|run`, `flush`,
    `reset`, `move`, `clone`, `credentials.ephemeral`, `credentials.reveal`, `engines.list`. Destructive: `delete`,
    `reset`, `flush`, `move`, `upgrade.run`.
35. **Permissions:** `databases:read`, `databases:write`, `databases:delete`, `databases:reveal`, `databases:connect`.
    Topic `databases`: `id, resource_id, engine, version, phase, conditions[], exposed, updated_at`.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/database-engine` | T1 | new: `DatabaseEngine`, `EngineOp`, `WorkloadFragment`, `BackupMethod`, `MetricProbe`, `EngineDrivers`, catalogue types, conformance scenarios |
| `crates/contracts/licences` | T1 | new: SPDX expressions, classes, `allowed_on(scope, provenance)` |
| `crates/plugins/databases` | T4 | new: kind, `p_databases`, programs, actions, HTTP, topic, schedules |
| `crates/plugins/db-{postgres,mysql,valkey,mongo,clickhouse,libsql}` | T4 | new drivers with `catalog.toml`, `params.toml` |
| `crates/plugins/db-fake` | T4 | new: in-memory engine (ops recorded, faults) |
| `crates/contracts/resources` | T1 | the `Placement` validator consults `licences` (H03 slot) |
| `crates/plugins/apps` | T4 | manifest v2 `databases[]` → `database` resources; v1 `database` unchanged |
| `packages/plugins/databases` | — | list and database page (Overview, Connect, Roles, Configuration, Extensions, Upgrades, Settings) |

## 5. CLI

`ever-one db engines`, `ever-one db create <name> --engine postgres --version 18 [--flavour vector] --project p --env e
[--target t] [--cpu 1000m --memory 1Gi --storage 10Gi]`, `ever-one db list|get|delete|start|stop|restart|resize`,
`ever-one db roles add <db> <role> --kind app [--conn-limit 20]`, `ever-one db rotate <db> --role app`, `ever-one db
expose <db> --allow 203.0.113.0/24`, `ever-one db ext enable <db> vector`, `ever-one db config set <db>
work_mem=64MB`, `ever-one db upgrade <db> --to 18 [--plan] [--method dump-restore]`, `ever-one db url <db> --role app
[--pooled] [--reveal]`. Interactive access is H18's `ever-one db shell <db> [--write]` on decision 20.

## 6. Acceptance criteria

- **A-H14-1** The `database-engine` conformance suite (create, roles, rotate, ephemeral credentials, expose, config
  reload and restart, extension, minor upgrade, backup-method hook, delete) passes for every driver on `node-sandbox`, for
  `postgres` on `kube-sandbox` (CloudNativePG), and for `db-fake` in unit CI.
- **A-H14-2** `mongodb`, `dragonfly` and a `LicenseRef-unknown` image on a platform target are refused with
  `licence_restricted_on_managed_capacity`; on a BYO target they pass after an acknowledgement; control: `valkey` on
  the platform target passes; a modified `redis` digest is refused everywhere.
- **A-H14-3** `attach` into a `ever.fleet-shared` cluster is refused for every workspace but the staff platform
  workspace on a GitOps target (matrix); control: the staff case renders the 6902 role patches and the OpenBao write.
- **A-H14-4** Role matrix (DDL, DML, SELECT, connection limits, statement timeouts) on Postgres, MySQL, MariaDB;
  Ever Ops' variables are injected from `url_vars`; two logical databases on one instance never share a role name.
- **A-H14-5** Rotation at 200 req/s: zero authentication failures; old login disabled at the end; a consumer whose
  redeploy fails keeps the old login enabled; control: rotation with slots disabled (test flag) shows failures.
- **A-H14-6** No password value in releases, events, program state, logs or exec argv (planted-value scan; a
  deliberately leaked value proves the scan).
- **A-H14-7** Public exposure: verify-full from an allowed CIDR works; another CIDR and plaintext fail; per engine.
- **A-H14-8** Certificate renewal at two-thirds of lifetime (fake clock) reloads the engine; an open session survives.
- **A-H14-9** Every parameter rule refuses a bad value; reload/restart classification matches a 20-parameter Postgres
  matrix; forbidden parameters refused.
- **A-H14-10** `vector` on flavour `vector` works; `postgis` on `standard` is refused naming the flavour that has it;
  `pg_cron` plans a restart.
- **A-H14-11** `url_pooled` serves app traffic; `url_session` holds an advisory lock across statements; control: the
  same lock through `url_pooled` is shown not to hold.
- **A-H14-12** A minor bump keeps data; 17 → 18 on seeded data keeps row counts and updates extensions; without a proof
  the upgrade is refused (fake `BackupProofs`); control: with a proof it runs.
- **A-H14-13** Each gated operation of decision 31 is refused without a proof or override; overrides are audited and
  refused on protected environments.
- **A-H14-14** A cluster without the CloudNativePG capability refuses Postgres placement naming the operator.
- **A-H14-15** Disk guard: at 96 % the database turns read-only with an event; below 90 % writable again.
- **A-H14-16** Ephemeral credentials expire after their TTL (fake clock), are read-only without `write`, never equal
  an app password, and are audited.
- **A-H14-17** Every action is on REST, CLI, MCP and console (surface-parity test); `GET /v1/databases/engines` lists
  versions, EOL, licence class and managed availability.

## 8. Not in this spec

Backups, restore, import of external dumps (H15); standbys, failover, PITR, read replicas, forks, low-downtime upgrades
(H29); volumes and snapshots (H13); metrics storage, dashboards, alerts, log forwarding (H16); notification channels
(H17); terminal and port-forward plumbing (H18); per-tenant orchestration (H20); data services beyond this list as
catalogue templates (H22); billing (H24: no database-time meter; a database is workload or machine time, spec 001 D18);
HA for MySQL, MariaDB, Valkey, ClickHouse and libSQL replicas, and MySQL pooling (later specs); private networks and
private endpoints (H26, H32); databases on dedicated VMs (H31); a pre-issued certificate pool, a shared SNI-routed port
for direct-TLS Postgres clients, an in-browser data browser and query insights (later).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H14-1 | The operated-software licence policy | As decisions 8–9 say. |
| Q-H14-2 | Databases of Ever's own apps: the fleet's shared cluster or own clusters | `attach` on the fleet's shared cluster `pg`; a dedicated CNPG cluster is one placement change away; customers never on `pg`. |
| Q-H14-3 | Default Redis-compatible engine | Valkey. |
| Q-H14-4 | Superuser access | Never revealed on Ever-managed capacity; revealable (audited) on own targets. |
| Q-H14-5 | Certificates for exposed databases | Public via DNS-01 on the generated host; private CA fallback. |
| Q-H14-6 | Automatic minor updates | On, in the database's maintenance window (H01's `MaintenanceWindow`, default Sunday 02:00 UTC for 120 minutes), after a proven backup. |
| Q-H14-7 | EOL handling | Warn, never force; refuse new instances of EOL majors. |
| Q-H14-8 | Automatic storage growth | None; `DiskPressure`/`DiskFull` events and the read-only guard. |
| Q-H14-9 | Engines beyond the list | H22 templates; a template may name a driver later. |
| Q-H14-10 | PgBouncer by default | Off; one toggle; session mode for `owner` always. |

## 10. Constitution check

I (a plugin; drivers through a contract with `db-fake`; no plugin edges) ✓ · II (no new linked dependency; operated
engines follow decision 9) ✓ · III (passwords only in the secrets backend; export before destroy through H15) ✓ · IV
(topic with allow-listed fields; live conditions) ✓ · V (lists on the seeded corpus) ✓ · VI ✓ · VII (A-H14-1…17 with
controls) ✓ · VIII (self-host needs no new service) ✓ · IX (decision 34) ✓ · XII ✓ · XIII (D-H0) ✓.
