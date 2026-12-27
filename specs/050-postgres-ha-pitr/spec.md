# Spec H29: PostgreSQL high availability, point-in-time recovery, read replicas and forks

**Parents:** H14 (the `database-engine` contract, the PostgreSQL engine, versions, credentials, extensions, pooling,
exposure), H15 (destinations, logical backups, retention, encryption, verification by restore), H13 (node-local volumes,
resize), [H26](../047-node-pools/spec.md) (pools, `ha_member` spread, service VIPs, drain hooks),
[H27](../048-cloud-providers/spec.md) (spread groups, power state), H07/[H28](../049-managed-kubernetes/spec.md)
(CloudNativePG on clusters), H12 (previews use forks), [target architecture](../hosting/01-target-architecture.md) §8.

---

## 1. What this adds

| Piece | Where |
|---|---|
| **Topology**: `ha` = `none`, `async` or `sync`; standbys, read replicas, members spread over failure domains | H14's PostgreSQL engine plugin (working id `db-postgres`, schema `p_db_postgres`): `ha`, `members` |
| **Control-plane-driven failover on nodes**: detection with standbys as witnesses, a leader lease with self-fencing, parallel fencing, a lag guard, promotion, repointing, rejoin by `pg_rewind` | programs `pg.failover`, `pg.switchover`, `pg.rebuild_member`; agent module `postgres` (`node-proto` `db.postgres.*`, additive) |
| **CloudNativePG on Kubernetes**: the same model rendered to `Cluster`, observed and reported identically | `db-postgres` Kubernetes driver (H14) |
| **Continuous WAL archiving** to S3-compatible storage, archive health, recoverability window | pgBackRest on nodes, barman-cloud plugin on Kubernetes; programs `pg.archive_watch`, `pg.recoverability` |
| **Point-in-time restore** (always into a new instance) and **restore in place** (fork + endpoint swap) | `pg.fork`, `pg.restore_in_place` |
| **Forks** at a timestamp, with a pre-connection SQL hook (H12 previews) | `databases.fork` action |
| **Maintenance windows, rolling minor upgrades, low-downtime major upgrades** | `pg.minor_upgrade`, `pg.major_upgrade`; `p_db_postgres.upgrades` |

## 2. User scenarios

1. **The primary dies (P1).** `orders-db` (`ha: async`, pool `fra`): its primary's process dies and will not restart
   within 10 s; One fences it, promotes the standby, moves `orders-db.production.internal` to it, and the app writes
   again in under 30 s; the old primary rejoins via `pg_rewind`. *Test:* writer harness on a 3-node sandbox.
2. **A node loses power (P1).** Same, with the primary's node off; the lease bounds the old primary. *Test:* < 30 s.
3. **No lost commits (P1).** `billing-db` (`ha: sync`, two standbys) fails over 20 times at random moments; every commit
   the writer saw acknowledged is present afterwards. *Test:* acknowledged-commit log diffed after each failover.
4. **No split brain (P1).** The primary is cut off from One and from its standbys but a client on its own node keeps
   writing; once the lease lapses its writes fail, and only then is the standby promoted. *Test:* partition in the
   sandbox; probes on both instances every 100 ms.
5. **Restore to a chosen second (P1).** A user deleted rows at 14:03:27; they fork `orders-db` at 14:03:26 into
   `orders-db-restore`, check it, then "restore in place" swaps the endpoints, keeping the old instance for 7 days.
   *Test:* timestamped rows; fork contains exactly those ≤ T.
6. **A preview database (P1).** H12 asks for a fork of staging's database at `latest`, `ha: none`, no archive, with a
   masking script that runs before any app connects; deleted when the preview closes. *Test:* connection refused until
   the script ends; source checksum unchanged.
7. **Major upgrade with seconds of downtime (P2).** 17 → 18 by logical replication into a new instance set; the old set
   is kept 7 days for rollback. *Test:* 10 GiB sample, write gap measured, table checksums equal.
8. **Archiving breaks (P2).** Revoked bucket credentials show "archiving failing since 14:05" within 2 minutes, notify,
   and block a major upgrade until healthy. *Test:* blocked destination in `s3-sandbox`.

## 3. Decisions

### 3.1 Scope

1. **H29 extends H14's PostgreSQL engine.** H14 owns the engine contract, versions, credentials and their rotation,
   extensions, pooling, configuration and exposure; H15 owns destinations, logical backups, GFS retention, spec 019
   encryption and verification by restore. H29 adds topology, failover, continuous archiving and PITR, forks, maintenance
   windows and upgrades. It lives in H14's PostgreSQL driver plugin `db-postgres` (schema `p_db_postgres`); the
   `databases` plugin (H14) keeps the resource, roles and credentials.
2. **Two runtimes, one model.** On nodes and pools (H05, H26) One drives replication and failover itself; on Kubernetes
   (H07, H28) CloudNativePG (Apache-2.0) drives them and One configures and observes. API, console, events and the
   acceptance tests are the same; where behaviour differs, the decision says so.
3. **Majors** with HA and PITR: H14's list (15–18); failover of logical slots needs 17+.
   One never operates the platform's shared Postgres or Ever's own databases; those stay on the platform's GitOps path.

### 3.2 Topology

4. **`ha`:** `none` (one instance); `async` (primary + 1 standby); `sync` (primary + 2 standbys,
   `synchronous_standby_names = 'ANY 1 (…)'`, `synchronous_commit = on`). A single synchronous standby is refused (losing
   it would stop every write). Standbys are hot but serve reads only with `standbys_serve_reads: true` (default off, so
   failover candidates stay unloaded).
5. **Read replicas:** 0–5 extra asynchronous instances, never failover candidates (a person may promote one into a new
   database); allowed in another region of the workspace over the mesh (H26); the recommended endpoint for analytics
   and a valid source for forks. A replica that applies no WAL for
   15 minutes while the primary advances is rebuilt; a replica lagging more than `max_read_lag` (default 30 s) leaves the
   read endpoint until it catches up.
6. **Placement:** members are `ha_member` processes (H26 decision 9: required spread by node, preferred by zone; the
   zone is H27's `zone` or, on own servers, the node label `ever.zone`, H04) and share the database's H27 spread group
   where the provider has one. `ha: async` needs a pool of ≥ 2 nodes, `sync` ≥ 3;
   HA on a single `node` target is refused with that reason. Each member has its own node-local volume (H13); the
   scheduler never moves a member — members are rebuilt (decision 16).
7. **Instance settings set by H29:** data checksums at `initdb` (detects corruption, enables `pg_rewind`);
   `wal_level = replica` (`logical` when the user enables logical replication); one physical replication slot per member
   with `max_slot_wal_keep_size` = 10 % of the volume (at least 4 GiB), so a dead standby invalidates its slot (event)
   instead of filling the disk; `archive_timeout = 60 s`. Restart-sensitive settings are applied in a safe order across
   members: increases on standbys first, decreases on the primary first.

### 3.3 Endpoints

8. **Clients connect by name:** `<db>.<env>.internal` (read-write, always the primary) and `<db>-ro.<env>.internal`
   (replicas, plus standbys when they serve reads). On pools these are H26 service VIPs whose endpoints the failover
   program moves (no DNS change, no client cache problem); on a single node they are H05 network aliases. H06 public TCP
   exposure and H14's pooler follow the primary. On Kubernetes they map to CloudNativePG's `-rw` and `-ro` Services.
9. App configuration (H09 references) always uses the names, never instance addresses.

### 3.4 Failover on nodes

10. **Signals:** each member's agent probes PostgreSQL every 2 s (`pg_is_in_recovery()`, current/received/replayed LSNs,
    WAL receiver status, `pg_stat_replication` on the primary), reports changes at once and a summary every 5 s; One keeps
    the primary's last known LSN.
11. **The primary is failed** when (a) its agent reports PostgreSQL not accepting connections and the local restart
    (crash recovery, H05 supervisor) has not brought it back within `restart_grace` (10 s); or (b) its node link has been
    silent for 10 s **and every standby** either reports its WAL receiver disconnected for ≥ 5 s or sits on a node the
    provider reports `off`/`missing` (H27). A primary still streaming to any standby is never failed over because One lost
    its link; that raises `PrimaryUnreachableFromControlPlane` instead.
12. **Leader lease with self-fencing:** the primary's agent renews a lease with One every 5 s, valid 20 s counted from
    the moment the agent **sent** the request (monotonic clock), so the agent's expiry is never later than One's record.
    When the lease has lapsed **and no standby is streaming from it**, the agent fences locally (decision 13, first
    mechanism). With a standby still streaming, the primary keeps serving through a control-plane outage — One cannot fail
    over in that state (decision 11), so the two cannot overlap. `ha: none` databases hold no lease.
13. **Fencing** (in parallel; any success is a positive fence): the old primary's agent replaces `pg_hba.conf` with a
    replication-only file, terminates client backends, stops PostgreSQL (`pg_ctl stop -m fast`) and writes a `fenced`
    marker that blocks any restart until One clears it; every reachable standby detaches from the old primary
    (`primary_conninfo` emptied, confirmed) so none can keep it alive; every pooled node drops the old primary from the
    read-write VIP (H26 `services.apply`); the provider powers the old node off (H27) **only** when the node hosts nothing
    but this database's members (`dedicated_nodes: true`). Without a positive fence One waits for its lease record + 1 s.
14. **Choosing the new primary:** standbys `streaming` or `catching-up`; in `sync` only members of the synchronous set
    (zero committed-data loss); then highest received LSN; then the zone of most read-write callers; then the oldest
    member. **Lag guard (async):** refused when the best candidate is more than `max_failover_lag_bytes` (16 MiB) behind
    the old primary's last known LSN — the database turns `failover-blocked` (`NeedsHuman`, H02): wait for the old primary,
    or "promote anyway" after a typed confirmation that shows the estimated loss in bytes and time, audited.
15. **`pg.failover`** (exclusivity group `db-topology:<id>`, `Refuse`): `detect` → `choose` → `fence` (children) →
    `wait_fenced` → `promote` (`pg_promote(wait => true)`, new timeline) → `lease` (new epoch) → `repoint` (VIP endpoints;
    other members follow with `recovery_target_timeline = latest`; in `sync` the synchronous set is rebuilt with a new
    member) → `report` (event `database.failover` with seconds from detection to promotion and estimated loss, H17; audit
    row) → child `pg.rebuild_member`. **Budget: under 30 s from failure to a writable new primary** (detection ≤ 10 s,
    positive fence ≈ 2 s or lease ≤ 16 s, promotion ≤ 3 s, repoint ≤ 2 s).
16. **Rejoin** (`pg.rebuild_member`): when the old node returns, `pg_rewind` against the new primary and start as a
    standby; when that fails or the node is gone, a new member is cloned on another node (`pg_basebackup` from a standby,
    or a restore from the archive plus streaming); the old volume is kept 7 days (H13), never deleted automatically.
17. **Planned switchover** (`pg.switchover`, used by maintenance, upgrades and H26 drains): `CHECKPOINT` → primary
    read-only → wait until the target has replayed the primary's final LSN (zero loss in every mode) → promote → repoint
    → old primary restarts as a standby (no rewind). Write gap under 10 s; open connections to the old primary close;
    reads continue.
18. **Logical slots** (change-data-capture consumers): on 17+, standbys run `sync_replication_slots = on` and slots are
    created with `failover = true`; a switchover waits until slots are synced; an unplanned failover to a standby without
    them emits `database.cdc_resync_needed` naming the slots.
19. **Failover needs One.** A control plane that is down cannot fail databases over (primaries with streaming standbys
    keep serving, decision 12). A self-hosted single-process One is a single point of failure for failover; H35 covers
    running several workers.

### 3.5 Kubernetes

20. **CloudNativePG `Cluster`:** `instances` = 1 + standbys + replicas; `sync` → `postgresql.synchronous { method: any,
    number: 1, dataDurability: required }`; `failoverDelay: 0`; `switchoverDelay: 60`; `primaryUpdateStrategy:
    unsupervised` with `primaryUpdateMethod: switchover`; pod anti-affinity required by node, preferred by zone;
    `enablePDB: true`. CloudNativePG detects, fences and promotes; One reads `status.currentPrimary`, phase and the
    instances' LSNs through a monitoring role and emits the same `database.failover` event. The async lag guard cannot be
    enforced by One here; the console recommends `sync` and reports the observed loss after the fact.
21. **Read replicas on Kubernetes** are extra instances behind `-ro`; a replica in another cluster is a CloudNativePG
    replica cluster bootstrapped from the source's object store (P2).
22. **Operator status is not evidence.** `lastSuccessfulBackup` and `firstRecoverabilityPoint` are never used; archive
    health and recoverability come from PostgreSQL (`pg_stat_archiver`) and the object store (decisions 24, 27).

### 3.6 Continuous archiving and PITR

23. **Tools.** On nodes, **pgBackRest** (MIT, operated inside the database image): asynchronous `archive-push` (4
    processes), a full backup weekly and block-incremental backups daily, taken from a standby when one exists, into the
    database's H15 S3-compatible destination under `pgbackrest/<database id>/`, with **client-side repository encryption**
    (`aes-256-cbc`, a per-database passphrase sealed in `secrets-ever`, delivered just in time). On Kubernetes,
    **CloudNativePG's barman-cloud plugin**: one `ObjectStore` per database with its own prefix, a daily
    `ScheduledBackup`, continuous WAL archiving; encryption is bucket-side only (Q-H29-4). PITR archives use these tools'
    own formats; H15's logical backups keep the spec 019 format (Q-H29-3). On nodes, standbys run `archive_mode =
    always`, so WAL a failover candidate received is archived even if the old primary never archived it (no gap before
    a failover; the tool accepts identical duplicates). H29 registers the method `physical` in H15's `BackupSources`, so
    base backups appear in H15's catalogue, retention view and events. **Destination credentials never leave One** (H15
    decision 6): both tools talk S3 to an **archive gateway** — the agent on nodes (`127.0.0.1`), H07's cluster agent on
    Kubernetes — with a local per-database key; for each S3 operation the gateway gets a presigned request from One over
    the link, restricted to the database's prefix (PUTs presigned in batches of 100), so a database reads and writes
    only its own prefix (Q-H29-11). For throughput, the archive policy may opt in to short-lived prefix-scoped
    credentials on the node instead (H15 decision 6: `node_credentials: scoped`, set by an admin, audited, only where
    the provider can scope keys); the main bucket credential never leaves One.
24. **Archive health,** every minute: `pg_stat_archiver` on the primary (`last_archived_time`, `last_failed_time`,
    `failed_count`) and the newest object in the archive. `archiving-failing` when the last failure is newer than the last
    success, or nothing was archived for 5 minutes under write load; base backup overdue after 26 h. Events (H17)
    `database.archiving_failing`, `database.archiving_recovered` and `database.base_backup_overdue`; default alerts
    (H16).
25. **Backups-first:** every disruptive H29 operation — major upgrade, switchover outside an emergency, member rebuild,
    restore in place — first checks archive health and a base backup newer than 26 h, and takes one if missing (backups first,
    applied to customers' databases).
26. **PITR window:** 7 days by default (1–35); retention keeps enough full and incremental backups and WAL to cover it
    plus one full backup; expiry runs through the tool's own `expire`, never by deleting objects behind it. An optional
    second destination in another region or provider receives the same archive (pgBackRest `repo2`; a second
    `ObjectStore`), so losing a region keeps PITR.
27. **Recoverability window** shown and enforced = [stop time of the oldest retained base backup, last commit in the
    newest archived WAL], computed every 10 minutes from the archive itself (`pgbackrest info --output=json`; the object
    listing on Kubernetes).
28. **Point-in-time restore always creates a new instance** (a fork, decision 29) with `recovery_target_time = T`,
    `recovery_target_inclusive = true`, `recovery_target_action = promote`; T is validated against the window to the
    second. **Restore in place** = fork at T, then swap the resource's names, H09 references and pooler to the fork, and
    keep the old instance stopped for 7 days for a one-click rollback. Downtime = the swap.

### 3.7 Forks

29. **`databases.fork { source, at: <timestamp> | latest, placement, size, ha, pitr, ttl, post_fork_sql }`** creates a
    new database resource from the source's archive in the same runtime (across runtimes use H15's logical backup). It
    starts its own timeline (and archive unless `pitr: false`), gets new credentials (H14), runs `post_fork_sql` (masking
    or seeding; H12 owns the policy) **before** it accepts application connections, and is deleted at `ttl`. The source is
    never touched. H12 previews fork with `at: latest`, `ha: none`, `pitr: false`, ttl = the preview's life.
30. Fork duration is bounded by the restore speed of the destination; the console estimates it from the last base-backup
    size and the observed restore throughput. Copy-on-write forks from volume snapshots (H13) are a later optimisation.

### 3.8 Maintenance and upgrades

31. **One maintenance-window type for every disruptive program:** H01's `MaintenanceWindow { days, start_utc, minutes
    }` (H01 decision 28, `crates/contracts/resources`), stored per database here (default Sunday 02:00 UTC, 2 h) as
    H26, H28, H30 and H31 store theirs; waiting is H02's window gate (`Wait { until: Window(..) }`, H02 decision 9a).
    Automatic minor upgrades, restarts for restart-only settings, member replacement and H26 maintenance of a node
    holding a primary wait for the database's window; people can run them now (H02's audited `wake`).
32. **Minor upgrades** (`pg.minor_upgrade`): replicas, then standbys (stop, new image digest, start, catch up), then a
    switchover to an upgraded standby, then the old primary as a standby. Write gap = one switchover with HA, one restart
    without. Automatic in the window within 30 days of an upstream minor release (opt-out).
33. **Major upgrades** (`pg.major_upgrade`), after a preflight: target major supported by H14; every installed extension
    available for it; `pg_upgrade --check` on a scratch fork; for the logical method, a replica identity on every table and
    no large objects; the target image's collation provider and C library version (a change that alters collation lists
    the indexes needing `REINDEX` and is refused until acknowledged — fails closed). Methods:
    - **`logical`** (default when the preflight allows): a new instance set at the target major gets the schema
      (`pg_dump --schema-only`), subscribes to a publication `FOR ALL TABLES` and catches up; cut-over = source read-only →
      zero lag → sequences copied → names swapped (decision 28). Write gap: seconds.
    - **`pg_upgrade`** (fallback): source read-only → a standby replays to the final LSN and stops → `pg_upgrade --link`
      on it → it starts as the new primary at the target major → names swapped → new standbys cloned from it →
      `vacuumdb --analyze-in-stages` while serving. Write gap: the `--link` run (proportional to the schema, not the data).
    - **Kubernetes:** the `logical` method into a new `Cluster` by default, or CloudNativePG's declarative offline major
      upgrade (minutes of downtime) when chosen.
    The old instance set is kept stopped 7 days in every method (`rollback_until`); timings and the measured write gap are
    recorded in `p_db_postgres.upgrades`.
34. **Resize and moves converge by replacement:** CPU and memory change on standbys first, then a switchover; disks grow
    online (H13); moving to other nodes = add a member there, catch up, switch over, remove the old member. A live data
    directory is never copied.

### 3.9 Billing

35. **Time billing (spec 001 D18):** standbys and replicas are database instances billed like any workload (H24 has no
    database-time meter, Q-H24-4): on BYO nodes only the node fee applies; on Ever-managed capacity machine time at
    cost. Archive storage on an Ever-managed destination is passed through at provider cost (Q-H24-2). No fee per
    failover, fork or restore.

## 4. Plugin and crate surface

| Crate | Tier | Change |
|---|---|---|
| `crates/plugins/db-postgres` (H14) | T4 | `ha`, `members`, `leases`, `failovers`, `recoverability`, `forks`, `upgrades`; programs `pg.*`; node and Kubernetes drivers |
| `crates/contracts/node-proto` | T1 | `db.postgres.*` commands (additive, advertised in `hello`): `probe`, `lease.renew`, `fence`, `unfence`, `detach`, `promote`, `rewind`, `clone`, `archive.status`, `backup`, `restore` |
| `crates/runner-agent` (agent) | — | `postgres` module: probes, lease clock, local fence, commands through the engine's exec; the S3 archive gateway (also run by H07's cluster agent) |
| `crates/contracts/resources` (H01) | T1 | uses H01's `MaintenanceWindow` (decision 28) and H02's window gate (decision 9a); no change |
| `crates/contracts/database-engine` (H14) | T1 | `Topology`, `ForkRequest`, `UpgradeMethod`, recoverability types |
| `deploy/docker/postgres` | — | database images per major with pgBackRest, signed (spec 020 pipeline) |
| `tools/pg-writer` | T6 | the acknowledged-commit writer and two-primary probe used by the HA tests |
| `packages/plugins/db-postgres` | — | HA, backups/PITR, forks, upgrades and maintenance tabs on the database page |

## 5. Surfaces

REST (served by H14's `databases` router, which hands Postgres-only operations to `db-postgres` through the
engine contract; `db-postgres` mounts no router of its own): `/v1/databases/{id}/ha` (get, update
mode/standbys/replicas/settings), `…/switchover` (`target` optional),
`…/failover:promote-anyway` (only in `failover-blocked`), `…/recoverability`, `…/fork`, `…/restore` (`at`,
`in_place`), `…/rollback` (within `rollback_until`), `…/upgrade` (`?dry_run=true` returns the preflight),
`…/maintenance-window`, `…/members/{member}/rebuild`. CLI: `ever-one db ha|switchover|promote-anyway|recoverability|
fork|restore|rollback|upgrade|window|rebuild`. MCP tools for each; the assistant confirms promote-anyway, restore in place,
rollback and upgrades. Permissions: `databases:read`, `databases:operate` (switchover, fork, rebuild), `databases:manage`
(HA settings, upgrades, restore in place, rollback), `databases:force` (promote-anyway; owners). Protected environments
add H23 approvals to restore in place and major upgrades.

## 6. Acceptance criteria

- **A-H29-1** Killing the primary's process with its restart made to fail (`ha: async`, 3-node sandbox) gives a
  writable new primary through `<db>.<env>.internal` in < 30 s, and the old primary rejoins via `pg_rewind`; control: a
  plain kill recovers in place by crash recovery, with no failover.
- **A-H29-2** Powering off the primary's node gives a writable new primary in < 30 s on both fencing paths
  (`dedicated_nodes` true and false).
- **A-H29-3** `sync`: over 20 failovers at random moments every acknowledged commit survives; control: `async` with
  injected lag reports the loss it estimated.
- **A-H29-4** Partitioned primary: after lease lapse + 1 s it accepts no write, the promotion happens only after that,
  and the probes never see two writable instances.
- **A-H29-5** Cutting only One's link to the primary (replication intact) causes no failover and raises
  `PrimaryUnreachableFromControlPlane`; control: cutting replication too fails over.
- **A-H29-6** 64 MiB injected lag (async) → `failover-blocked`; promote-anyway needs the typed confirmation and writes an
  audit row.
- **A-H29-7** Planned switchover: zero loss and a write gap < 10 s (writer harness).
- **A-H29-8** PITR on nodes and on Kubernetes: a fork at T holds exactly the rows stamped ≤ T (one row per second).
- **A-H29-9** The recoverability window equals the tool's own report; a planted wrong operator status changes nothing
  shown (control: a real archive gap shrinks the window).
- **A-H29-10** A blocked destination turns `archiving-failing` within 2 minutes and blocks a major upgrade; control: a
  healthy archive lets it proceed.
- **A-H29-11** A fork accepts no application connection before `post_fork_sql` finishes; the source's table checksums
  are unchanged.
- **A-H29-12** Restore in place swaps names, keeps the old instance 7 days, and rollback restores the previous state.
- **A-H29-13** Minor upgrade: every member on the new digest; write gap ≤ one switchover.
- **A-H29-14** Major upgrade (logical): equal row counts and per-table checksums, sequences ≥ source, write gap < 30 s on
  a 10 GiB sample, rollback works; the `pg_upgrade` fallback passes the same checks; a missing extension or a table
  without replica identity is reported by the preflight.
- **A-H29-15** A lagging replica leaves the read endpoint and returns when caught up; a stalled replica is rebuilt after
  15 minutes (fake clock).
- **A-H29-16** No archive passphrase, replication password or credential appears outside sealed columns (planted-secret
  scan with a control).
- **A-H29-17** Kubernetes: a `sync` CloudNativePG cluster on `kube-sandbox`; deleting the primary pod produces
  `database.failover` with timings; archiving through the plugin; PITR fork.
- **A-H29-18** HA on a single node target is refused; `sync` on fewer than 3 pool nodes is refused; two members never
  share a node.
- **A-H29-19** Every action is reachable on REST, CLI, MCP and the console.
- **A-H29-20** While archiving works with the default policy, no destination credential exists on any node or pod
  (filesystem, environment and process scan); a request outside the database's prefix through the gateway is refused
  (control: its own prefix works); the gateway sustains 100 MiB/s of WAL on the sandbox. With the `scoped` opt-in, the
  node's credential expires and cannot read outside the prefix, and setting it as a non-admin is refused.

## 7. Not in this spec (named)

HA for other engines (MySQL/MariaDB, Valkey and others: later specs per engine; H14 lists them); pooling, credentials,
extensions, exposure (H14); logical backups, GFS retention, destinations, scheduled verification (H15); query and
replication dashboards (H16); masking policy for previews (H12); multi-primary or multi-region write setups (later);
automated cross-region disaster recovery (later); copy-on-write forks (later); Ever's own databases and the platform's shared
Postgres (not operated by H29).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H29-1 | Detection timings | 10 s restart grace, 10 s link silence, 5 s standby witness, 5 s lease renewals valid 20 s. |
| Q-H29-2 | Async lag guard | 16 MiB; above it a person decides (promote anyway is audited). |
| Q-H29-3 | PITR archive format | The archiving tools' own encrypted formats for WAL and base backups; spec 019's format is for logical backups and exports (H15). |
| Q-H29-4 | Encryption of Kubernetes archives | Bucket-side only, with one prefix and one credential per database; client-side encryption when the plugin offers it. |
| Q-H29-5 | Default PITR window | 7 days (1–35). |
| Q-H29-6 | Copy-on-write forks | Not in v1; forks restore from the archive. |
| Q-H29-7 | Default major-upgrade method | `logical` when the preflight allows, else `pg_upgrade --link`; old set kept 7 days. |
| Q-H29-8 | Automatic minor upgrades | On, in the window, within 30 days of a release. |
| Q-H29-9 | Standbys serving reads | Off by default. |
| Q-H29-10 | Power-off fencing | Only on nodes dedicated to the database's members. |
| Q-H29-11 | Archive credentials | Per-operation presigning through the gateway by default: One signs each request, no credential on the node (H15 decision 6). Short-lived prefix-scoped credentials are a per-policy opt-in for throughput (admin, audited) where the provider can scope keys. |

## 10. Constitution check

I (inside H14's engine plugin; agent commands through `node-proto`; no plugin edge) ✓ · II (pgBackRest MIT,
CloudNativePG Apache-2.0, barman-cloud operated unmodified under the operated-software policy, architecture §9; no new
linked dependency) ✓ · III (forks never touch the source; restore in place keeps the old instance 7 days; standard
PostgreSQL, archives readable by the upstream tools) ✓ · IV (member states, failovers and archive health live) ✓ · V
(30 s failover budget, A-H29-1/2) ✓ · VI ✓ · VII (writer harness, chaos on real VMs, controls for every absence) ✓ · VIII
(optional; a database without HA needs nothing new) ✓ · IX ✓ · XII (`docs/platform/databases-ha.md`) ✓ · XIII (D-H0) ✓.
