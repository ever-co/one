# Plan H14: managed databases

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model (`p_databases`, migrations owned by the `databases` plugin)

```sql
CREATE TABLE p_databases.databases (
  resource_id TEXT PRIMARY KEY,                 -- res_… (H01 envelope; kind = 'database')
  workspace_id TEXT NOT NULL,
  engine TEXT NOT NULL, flavour TEXT NOT NULL DEFAULT 'standard',
  version_major TEXT NOT NULL, version_full TEXT, image_digest TEXT,
  mode TEXT NOT NULL DEFAULT 'dedicated' CHECK (mode IN ('dedicated','attach')),
  attach_cluster TEXT,                           -- CNPG cluster ref when mode = attach
  licence_spdx TEXT NOT NULL, licence_class TEXT NOT NULL,
  tls_mode TEXT NOT NULL DEFAULT 'public' CHECK (tls_mode IN ('public','private')),
  ca_id TEXT,                                    -- private CA (p_databases.cas)
  exposure JSONB,                                -- {node_port, ip_allow[], host}
  pooler JSONB,                                  -- {enabled, default_pool_size, max_client_conn}
  params JSONB NOT NULL DEFAULT '{}', params_pending JSONB,
  maintenance JSONB NOT NULL DEFAULT '{"day":"sun","start":"02:00","hours":2,"auto_minor":true}',
  disk_guard BOOLEAN NOT NULL DEFAULT true,
  admin_secret_ref TEXT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE p_databases.logical (
  id TEXT PRIMARY KEY,                           -- dbl_<ulid>
  resource_id TEXT NOT NULL REFERENCES p_databases.databases(resource_id),
  name TEXT NOT NULL, extensions TEXT[] NOT NULL DEFAULT '{}', init_ref TEXT,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ,
  UNIQUE (resource_id, name)
);
CREATE TABLE p_databases.roles (
  id TEXT PRIMARY KEY,                           -- dbr_<ulid>
  resource_id TEXT NOT NULL REFERENCES p_databases.databases(resource_id),
  logical_id TEXT REFERENCES p_databases.logical(id),
  name TEXT NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('owner','app','worker','ro','custom')),
  grants JSONB, conn_limit INT, statement_timeout_ms INT,
  slot_active CHAR(1) NOT NULL DEFAULT 'a' CHECK (slot_active IN ('a','b')),
  secret_ref TEXT NOT NULL, rotation_days INT, rotated_at TIMESTAMPTZ,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ,
  UNIQUE (resource_id, logical_id, name)
);
CREATE TABLE p_databases.cas (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, cert_pem TEXT NOT NULL,
  key_sealed TEXT NOT NULL, not_after TIMESTAMPTZ NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_databases.licence_acks (workspace_id TEXT, spdx TEXT, accepted_by TEXT NOT NULL,
  accepted_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (workspace_id, spdx));
CREATE TABLE p_databases.temp_logins (id TEXT PRIMARY KEY, resource_id TEXT NOT NULL, role_id TEXT NOT NULL,
  account_id TEXT NOT NULL, login TEXT NOT NULL, expires_at TIMESTAMPTZ NOT NULL, revoked_at TIMESTAMPTZ);
```

`key_sealed` and the admin credential are declared in `sealed_columns()` (`ever-one reseal` covers them). Passwords
live in the secrets backend under `db/<resource>/<role>` (decision 17), never in these tables.

## 2. Contracts

- `crates/contracts/database-engine`:
  `trait DatabaseEngine { fn id(&self) -> &'static str; fn catalog(&self) -> &Catalog; fn compile(&self, spec:
  &DbSpec, cx: &DbCtx) -> Result<WorkloadFragment, Problems>; fn render_kubernetes(&self, spec, cx) ->
  Option<Vec<K8sObject>>; fn bootstrap_ops(..) -> Vec<EngineOp>; fn role_ops(&self, diff: &RoleDiff) ->
  Vec<EngineOp>; fn rotate_ops(&self, role: &Role, slot: Slot) -> Vec<EngineOp>; fn config_plan(&self, diff) ->
  ConfigPlan; fn extension_ops(..); fn tls_ops(..); fn health_check(&self) -> Probe; fn metric_probe(&self) ->
  MetricProbe; fn connection_urls(&self, role, mode, endpoint) -> Urls; fn backup_methods(&self) ->
  Vec<BackupMethod>; fn upgrade_plan(&self, from, to) -> Result<UpgradePlan, Problems>; fn disk_guard_ops(&self, on:
  bool) -> Vec<EngineOp>; }`. `EngineOp::{Sql { statements, as_role, database }, Cli { argv, env_refs }}`; results
  parsed by the driver (`fn parse(&self, op, output) -> Result<OpResult>`).
- `BackupMethod { id, kind: logical|snapshot, dump: Vec<EngineOp>, restore: Vec<EngineOp>, verify_checks:
  Vec<EngineOp>, needs_scratch_bytes: fn(size) -> u64 }` is the seam H15 consumes (H15 owns running it).
- `crates/contracts/licences`: `Class`, `classify(spdx_expr) -> Class` (an `OR` picks the most permissive choice
  offered, an `AND` the most restrictive term), `allowed_on(scope: Platform|Workspace, provenance:
  UpstreamUnmodified|CatalogBuilt|Custom, class) -> Result<(), Refusal>`.

## 3. Programs (H02)

| Program | Steps |
|---|---|
| `databases.provision` | `validate` (placement + licence) → `secrets` (generate admin + roles, H09) → `certificate` (H06 or private CA) → `apply` (H03 rollout of the fragment / H07 objects) → `wait_ready` → `bootstrap` (ops: roles, `REVOKE CONNECT`, pooler auth function, `ever_monitor` for the `MetricProbe`, extensions, init SQL) → `outputs` (publish references) → `backup_policy` (H15 default policy) → `done` |
| `databases.reconcile` | per resource, H02 reconcile helper: role diff, params diff (reload now, restart → window), extension diff, exposure diff, certificate expiry, EOL events, disk guard |
| `databases.rotate` | decision 18 |
| `databases.upgrade` | decision 33; `on_fail` = keep the old instance serving (dump-restore) or restore the pre-change backup to a new resource (in place), never delete |
| `databases.move` / `clone` / `reset` | `prove` (H15) → `quiesce` → `final_backup` → `restore` (H15 child) → `repoint` (H09) → `retire_old` (24 h timer) |
| `databases.ephemeral_credential` | `temp_login` (ro, or app with `write`) → hand the credential to the caller (H18's session, never stored) → `expire` (deadline = TTL) → `revoke` |

Exec of ops goes through `WorkloadTarget::exec` with the admin credential as an exec env reference resolved by the
agent just in time (H04 decision 12). Kubernetes Postgres roles are declarative (`managed.roles`); only extensions,
grants and checks use exec.

## 4. Drivers

- `db-postgres`: flavours map to images (`postgres`, `postgis/postgis`, `pgvector/pgvector`, the TimescaleDB
  Apache-2.0 image, `ghcr.io/ever-co/ever-postgres-full`, `ghcr.io/ever-co/ever-postgres-documentdb`); the two
  Ever-built images and the `pg_upgrade` images (`ever-postgres-upgrade:<from>-<to>`) are built by H11's pipeline
  with SBOM and signature (spec 020). `pg_hba.conf` and `postgresql.conf` generated; CNPG render.
- `db-mysql`: MySQL and MariaDB share grants code; dual passwords on MySQL, slots + roles on MariaDB.
- `db-valkey`: Valkey/Redis/KeyDB/Dragonfly; ACL file generated; AOF `everysec` + RDB on by default; `tls-port`.
- `db-mongo`: `ferretdb` = two processes (FerretDB + `documentdb` Postgres) in one resource; `mongodb` single-node
  replica set; both speak the MongoDB wire protocol for clients.
- `db-clickhouse`: users XML generated, SQL-defined roles, ports 9000/8123 internal, 9440/8443 TLS.
- `db-libsql`: JWT key pair (sealed), `a: ro` read-only tokens, HTTP route exposure.

## 5. Frontend

`packages/plugins/databases`: `/projects/:p/databases`, database page tabs (Overview: status, version, size,
connections, conditions; Connect: per-role URLs with copy, reveal, public exposure, CA download, the `db shell` hint;
Roles; Configuration with reload/restart badges; Extensions; Upgrades with the plan; Settings: maintenance window,
rotation, disk guard). Backups (H15), Metrics and Logs (H16) tabs are contributed by those plugins. Live via topic
`databases`.

## 6. Tests

Unit: licence classifier (SPDX corpus incl. `OR`/`AND`), params schemas, rotation state machine, URL builders.
Integration (real Postgres for One's own state): placement refusals, fleet guard, programs under crash injection
(H02 harness), no secret at rest. Sandbox: conformance per driver on `node-sandbox`; CNPG on `kube-sandbox`; load
during rotation; TLS with a local ACME server (`edge-sandbox`). Golden: CNPG objects and the fleet 6902 patches.

## 7. Phases

1. Contracts (`database-engine`, `licences`), `db-fake`, conformance scenarios, catalogue endpoint.
2. `databases` plugin + `db-postgres` on nodes: provision, roles, outputs, link, ephemeral credentials.
3. Rotation, exposure, TLS (public + private CA), pooling.
4. Params, extensions, init SQL, metrics hooks, conditions, disk guard.
5. Upgrades (minor, major, dump-restore), move/clone/reset with H15 proofs.
6. Kubernetes: CNPG render, StatefulSets, attach mode + fleet GitOps patches.
7. Other drivers: `db-mysql`, `db-valkey`, `db-clickhouse`, `db-mongo`, `db-libsql`.
8. Console pages, docs `docs/platform/databases.md` (new), `docs/platform/licences.md` (new).
