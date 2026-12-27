# Plan H29: PostgreSQL HA and PITR

Spec: [spec.md](spec.md).

## 1. Data (H14's PostgreSQL engine plugin; working schema `p_db_postgres`)

```sql
CREATE TABLE p_db_postgres.ha (
  database_id TEXT PRIMARY KEY,                -- the H14 database resource
  mode TEXT NOT NULL DEFAULT 'none' CHECK (mode IN ('none','async','sync')),
  replicas INT NOT NULL DEFAULT 0 CHECK (replicas BETWEEN 0 AND 5),
  standbys_serve_reads BOOLEAN NOT NULL DEFAULT false,
  max_failover_lag_bytes BIGINT NOT NULL DEFAULT 16777216,
  max_read_lag_s INT NOT NULL DEFAULT 30, restart_grace_s INT NOT NULL DEFAULT 10,
  dedicated_nodes BOOLEAN NOT NULL DEFAULT false,
  pitr_enabled BOOLEAN NOT NULL DEFAULT true,
  pitr_window_days INT NOT NULL DEFAULT 7 CHECK (pitr_window_days BETWEEN 1 AND 35),
  archive JSONB,                               -- {tool: pgbackrest|barman-cloud, destination (H15 id), prefix}
  archive_key_sealed TEXT,                     -- pgBackRest repository passphrase (nodes only)
  maintenance_window JSONB NOT NULL DEFAULT '{"days":["sun"],"start_utc":"02:00","minutes":120}',
  auto_minor_upgrades BOOLEAN NOT NULL DEFAULT true,
  state TEXT NOT NULL DEFAULT 'healthy' CHECK (state IN
    ('healthy','degraded','failing-over','failover-blocked','archiving-failing','upgrading','restoring')),
  conditions JSONB NOT NULL DEFAULT '[]', generation BIGINT NOT NULL DEFAULT 0,
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE p_db_postgres.members (
  id TEXT PRIMARY KEY,                         -- pgm_…
  database_id TEXT NOT NULL REFERENCES p_db_postgres.ha(database_id),
  role TEXT NOT NULL CHECK (role IN ('primary','standby','replica')),
  runtime TEXT NOT NULL CHECK (runtime IN ('node','kubernetes')),
  server_id TEXT, assignment_id TEXT, volume_id TEXT,   -- nodes (H26 assignment, H13 volume)
  instance_name TEXT,                          -- kubernetes (CNPG instance pod)
  zone TEXT, sync BOOLEAN NOT NULL DEFAULT false,
  state TEXT NOT NULL CHECK (state IN ('creating','streaming','catching-up','stalled','fenced','promoting',
    'rewinding','rebuilding','failed','removed')),
  timeline INT, received_lsn PG_LSN, replayed_lsn PG_LSN, lag_bytes BIGINT, last_report_at TIMESTAMPTZ,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), removed_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX members_one_primary ON p_db_postgres.members (database_id)
  WHERE role = 'primary' AND removed_at IS NULL;

CREATE TABLE p_db_postgres.leases (
  database_id TEXT PRIMARY KEY, member_id TEXT NOT NULL, epoch BIGINT NOT NULL,
  granted_at TIMESTAMPTZ NOT NULL, expires_at TIMESTAMPTZ NOT NULL      -- receive time + 20 s
);

CREATE TABLE p_db_postgres.failovers (
  id TEXT PRIMARY KEY, database_id TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('unplanned','switchover','promote-anyway')),
  from_member TEXT, to_member TEXT, reason TEXT NOT NULL, fence_methods JSONB NOT NULL DEFAULT '[]',
  old_last_lsn PG_LSN, new_start_lsn PG_LSN, estimated_loss_bytes BIGINT,
  detected_at TIMESTAMPTZ, promoted_at TIMESTAMPTZ, writable_at TIMESTAMPTZ, ended_at TIMESTAMPTZ,
  outcome TEXT, created_by TEXT
);

CREATE TABLE p_db_postgres.recoverability (
  database_id TEXT PRIMARY KEY, earliest TIMESTAMPTZ, latest TIMESTAMPTZ, base_backups JSONB NOT NULL DEFAULT '[]',
  last_archived_at TIMESTAMPTZ, last_failed_at TIMESTAMPTZ, failed_count BIGINT, newest_object_at TIMESTAMPTZ,
  checked_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE p_db_postgres.forks (
  id TEXT PRIMARY KEY, source_database_id TEXT NOT NULL, fork_database_id TEXT NOT NULL,
  target_time TIMESTAMPTZ, latest BOOLEAN NOT NULL, purpose TEXT NOT NULL CHECK (purpose IN ('fork','restore','preview')),
  post_fork_sql_ref TEXT, ttl_until TIMESTAMPTZ, state TEXT NOT NULL, created_by TEXT,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), ready_at TIMESTAMPTZ
);

CREATE TABLE p_db_postgres.upgrades (
  id TEXT PRIMARY KEY, database_id TEXT NOT NULL, from_version TEXT NOT NULL, to_version TEXT NOT NULL,
  method TEXT NOT NULL CHECK (method IN ('minor-rolling','logical','pg_upgrade','cnpg-offline')),
  preflight JSONB NOT NULL, state TEXT NOT NULL, write_gap_ms BIGINT, old_set JSONB,
  rollback_until TIMESTAMPTZ, started_at TIMESTAMPTZ, ended_at TIMESTAMPTZ, created_by TEXT
);
```

`post_fork_sql` is stored as a secret reference (H09), never inline, because scripts may contain seed credentials.

## 2. Agent (`crates/runner-agent`, feature `postgres`)

| Piece | Behaviour |
|---|---|
| probe loop | every 2 s through the engine exec into the member container: recovery state, LSNs, WAL receiver, `pg_stat_replication`; change → event; 5 s summary |
| lease clock | primary only: `lease.renew` request every 5 s; expiry = send instant + 20 s (monotonic); on expiry with no standby in `pg_stat_replication` → local fence |
| local fence | write replication-only `pg_hba.conf` → `pg_reload_conf()` → terminate client backends → `pg_ctl stop -m fast` → marker `/var/lib/ever-one/pg/<member>/fenced`; the H05 supervisor refuses to start a member with the marker |
| commands | `db.postgres.{fence, unfence, detach, promote, rewind, clone, archive.status, backup, restore}`, each idempotent by key; long ones (`clone`, `restore`, `backup`, `rewind`) run as transient units with status polling (the H28 check/run/clean protocol) |

The marker survives agent restarts and reboots; only `unfence` from One (after a rewind or rebuild) removes it.

**Archive gateway** (`gateway` module, also compiled into H07's cluster agent): an S3-compatible listener on
`127.0.0.1:<port>` (nodes) or a ClusterIP Service in `ever-one-system` (Kubernetes) accepting SigV4 requests signed with
a local per-database key (generated by One, delivered in the member's desired state); for each operation it sends
`presign { database, method, key, query, content_sha256 }` over the link; One checks the key is under the database's
prefix, signs with the H15 destination's credential (`crates/s3`) and returns the URL; the gateway forwards and streams
the body. PUT presigns are requested in batches of 100 for queued WAL segments; multipart uploads presign each part.

## 3. Programs (H02)

| Program | Group / mode | Steps |
|---|---|---|
| `pg.reconcile` (one per database) | `db-topology:<id>` / Queue | desired members vs observed → create (assignment with `ha_member`, volume, `clone`) → slots and synchronous set → endpoints (`services.apply`, H26) → wait (checkup on reports, 30 s) |
| `pg.monitor` (schedule, 2 s per HA database, sharded) | — | evaluate decision 11 from member reports and link liveness → signal `pg.reconcile` / start `pg.failover` |
| `pg.failover` | `db-topology:<id>` / Refuse | `detect` → `choose` (lag guard; NeedsHuman on block) → `fence` (children: agent fence, detach every standby, VIP drop, provider power-off when dedicated) → `wait_fenced` → `promote` → `lease` → `repoint` → `report` → child `pg.rebuild_member` |
| `pg.switchover` | `db-topology:<id>` / Queue | backups-first (unless emergency) → `checkpoint` → `read_only` → `wait_replayed` → `promote` → `repoint` → `old_as_standby` |
| `pg.rebuild_member` | `pg-member:<id>` / Supersede | `wait_node` (≤ 30 min) → `rewind` → `start_standby` → `unfence`; else `clone_elsewhere` → `remove_old` (volume kept 7 days) |
| `pg.archive_watch` (schedule, 60 s) | — | read `pg_stat_archiver` + newest object → `recoverability` row → state and events |
| `pg.recoverability` (schedule, 10 min) | — | `pgbackrest info --output=json` / object listing → window |
| `pg.fork` | `db-fork:<id>` / Refuse | validate T in window → create database resource (H14) → `restore` (to T or latest) → `promote` → `post_fork_sql` (connections refused until done) → open → ttl timer |
| `pg.restore_in_place` | `db-topology:<id>` / Refuse | backups-first → child `pg.fork` → approval (H23 on protected envs) → swap names, references, pooler → stop old (kept 7 days) |
| `pg.minor_upgrade` | `db-topology:<id>` / Refuse | window → replicas → standbys → `pg.switchover` → old primary |
| `pg.major_upgrade` | `db-topology:<id>` / Refuse | backups-first → `preflight` (scratch fork, `pg_upgrade --check`, extensions, replica identity, collation) → method branch (`logical`: new set, schema, subscription, catch up, cut-over; `pg_upgrade`: read-only, replay, `--link`, start, clone standbys, analyze) → swap → keep old set 7 days |

Kubernetes driver: the same programs compile to CloudNativePG resources instead of agent commands (`Cluster` spec
patch through H07's apply client; `Backup`, `ScheduledBackup`, `ObjectStore`; `bootstrap.recovery` for forks;
`pg.failover` there only observes and reports).

## 4. Frontend (`packages/plugins/db-postgres`)

Database page tabs: **High availability** (mode, members with role, zone, node, lag bar, sync marker; switchover button;
failover history with timings), **Backups & PITR** (archive health, recoverability window as a timeline, "Restore to…"
date-time picker to the second, fork dialog), **Upgrades** (current version, available minors/majors, preflight report,
method, rollback banner while `rollback_until` runs), **Maintenance** (window editor, pending automatic actions). Live
through the engine plugin's topic.

## 5. Tests

- `tools/pg-writer`: inserts `(seq, ts)` rows at 50/s through `<db>.<env>.internal`, logs every acknowledged commit,
  and in probe mode tries a write on every member every 100 ms to detect two writable instances.
- Chaos on a 3-node `node-sandbox` pool: `kill -9` of the postmaster, VM power-off, nftables partitions (primary vs One,
  primary vs standbys, both), replay pause (`pg_wal_replay_pause()`) to create lag, blocked S3 credentials on
  `s3-sandbox`.
- Kubernetes: `kube-sandbox` with CloudNativePG and the barman-cloud plugin; pod deletion, PITR fork.
- Unit: candidate ranking, lag guard, lease arithmetic under clock skew (fake monotonic clocks), preflight rules.

## 6. Phases

1. Tables, topology reconcile on nodes (members, slots, synchronous set, endpoints), probes (A-H29-18, 16).
2. Lease, fencing, `pg.failover`, rejoin, switchover (A-H29-1..7).
3. pgBackRest archiving, health, recoverability, backups-first gate (A-H29-9, 10).
4. Forks, PITR, restore in place (A-H29-8, 11, 12); H12 hook.
5. Read replicas and lag handling; maintenance windows; minor upgrades (A-H29-13, 15).
6. Major upgrades, both methods (A-H29-14).
7. Kubernetes driver with CloudNativePG (A-H29-17).
8. Console and docs (A-H29-19).
