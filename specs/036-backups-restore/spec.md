# Spec H15: Backups and restore — proven backups of databases, volumes and One itself

**Parents:** [H14](../035-managed-databases/spec.md) (`BackupMethod`, the backups-first gate),
[H13](../034-volumes-storage/spec.md) decision 32 (`snapshot` + `stream_out`/`stream_in` for H15),
[H19](../040-jobs/spec.md) (system runs, cron grammar), [H29](../050-postgres-ha-pitr/spec.md) decisions 23–27
(physical archives in H15 destinations), [H35](../056-self-host/spec.md) decisions 15–17 (the `instance` subject),
[H01](../022-resource-model/spec.md) decision 11, H17; the backups-first rule: **a backup object without proof is not
a backup**, and a tool's own status field is not proof.

---

## 1. What this adds

| Piece | Where |
|---|---|
| **The `backups` plugin**: destinations, keys, policies, the catalogue, runs, verification, retention, copies, restores, and the machinery of One's own backup | new plugin `crates/plugins/backups`, schema `p_backups` |
| **The `backup` contract**: `BackupDestination` (+ registry), `BackupSources`, `BackupProofs` (the gate other specs call) | new T1 crate `crates/contracts/backup` (`ever-one-backup-api`) |
| **Destination providers** | `backup-s3` (any S3-compatible endpoint, with presets), `backup-fs`, `backup-sftp`, `backup-fake` |
| **A shared S3 client** moved out of the provisioner's archive store (behaviour unchanged) | new T2 crate `crates/s3` (`ever-one-s3`) |
| **A streaming packer** for the export format (format unchanged): several recipients, streamed entries | `crates/contracts/workspace-export` (`Packer`) |
| **The backup helper**: a static binary that dumps, packs, encrypts and uploads inside the source's own image | new T2 crate `crates/backup-helper` (`ever-backup-helper`, musl, x86_64 + aarch64) |
| API, CLI (`ever-one backups …`), MCP, console | `backups` plugin halves |

## 2. User scenarios

1. **A nightly backup with proof (P1).** Database `main` gets the default policy; at 03:17 the dump streams, encrypted,
   to the workspace's R2 bucket; One verifies the whole object; the first run and then weekly a test-restore proves it.
   The Backups tab shows "recovery point 03:21, last proven restore 2026-11-08 (4 min 12 s)". *Test:* `s3-sandbox`;
   `restore-verified` reached; one flipped byte fails verification.
2. **The bucket loses an object (P1).** The daily audit marks it `lost`, the recovery point moves back,
   `backup.object_missing` fires. *Test:* delete in the S3 double.
3. **Restore to a new database, then swap (P1).** Yesterday's backup becomes `main-restored`; "swap" re-points every
   consumer to it. *Test:* row counts equal; references re-pointed in one release per consumer.
4. **Restore in place with an undo point (P1).** One takes an `undo` backup, stops the consumers, restores, starts them.
   *Test:* the undo backup restores the pre-restore state.
5. **A volume with stop consistency survives a crash (P1).** The helper is killed mid-run; the program still restarts
   the stopped processes. *Test:* crash injection at every step.
6. **Failure reaches a person (P1).** Revoked destination credentials: the run fails, `backup.failed` and
   `backup.destination_unhealthy` reach the workspace's channel (H17); the destination is re-checked hourly.
7. **Cross-region copy (P2).** With the primary destination off, restore uses the copy. *Test:* two S3 doubles.
8. **Import an external dump (P2).** `dump.sql.zst` becomes a new Postgres database; a dump containing `\! rm -rf /` is
   refused naming the line. *Test:* fixtures.
9. **Disaster without One (P2).** With only the bucket and an identity file, `ever-one backups restore --from
   s3://… --identity key.txt` restores a database dump into any Postgres. *Test:* One's database absent.

## 3. Decisions

### 3.1 Ownership and contracts

1. **`backups` owns** destinations, keys, policies, the catalogue, runs, verification, retention, copies, restores and
   the machinery of One's own backup. **Sources** register into `BackupSources`: `databases` (H14) one per engine method,
   H13's `volumes` the `volume` source, H35's `instance` plugin the `instance` subject. H29's physical archives appear
   on the same Backups tab as read-only `physical` entries (recoverability window, base backups); their retention and
   expiry stay with the archiving tool (H29 decision 26). Those archives use the archiving tools' own formats, not
   spec 019's, and on Kubernetes are encrypted bucket-side only (H29 Q-H29-3, Q-H29-4); every backup H15 itself
   writes keeps the spec 019 format.
2. **`BackupDestination`** verbs: `check`, `begin_upload(key, part_size) → UploadPlan` (presigned part URLs issued in
   batches as the upload grows, or a local path for `backup-fs`), `complete_upload`, `abort_upload`, `head`,
   `get_range`, `presign_get(ttl)`, `list(prefix)`, `delete`, `copy_from`, `list_incomplete_uploads`,
   `scoped_credential(prefix, ttl)` (optional). Providers: `backup-s3`, `backup-fs`, `backup-sftp` (`russh`,
   Apache-2.0; phase 5), `backup-fake` (constitution I).
3. **`crates/s3`** is the provisioner's archive client moved into a T2 crate (SigV4 from `crates/crypto`, presigned
   multipart, list, head, copy, delete, multipart listing); the provisioner's tests are the guard. `storage-s3` is
   unchanged: its contract is for small objects.
4. **`BackupProofs::prove(resource, max_age) → Proof | NeedsBackup`** is the backups-first gate used by H14 (decision
   31), H13 (moves), H29, H35 (before an upgrade) and H01's destroy (the export).

### 3.2 Destinations

5. **A destination** = name, provider, endpoint, region, bucket, prefix, addressing, credentials (sealed in
   `secrets-ever` or a secret reference), residency code, scope (`workspace` or `platform`). S3 presets fill endpoint
   pattern and addressing: AWS S3, Cloudflare R2, Backblaze B2, Hetzner Object Storage, Wasabi, DigitalOcean Spaces,
   Scaleway, OVHcloud, MinIO, Garage, Ceph RGW, SeaweedFS, and "any S3 endpoint". Provider names appear only in the
   provider's own form (vendor-neutral copy).
6. **Bucket credentials never leave One:** nodes and pods upload every backup H15 runs through presigned URLs scoped to
   one run's object keys and 6 h (spec 019's pattern) — narrower than any per-resource bucket key. **Long-lived
   writers** (H29's WAL archiving with pgBackRest on nodes, CloudNativePG's `ObjectStore` on Kubernetes) use H29's
   **archive gateway** by default: One signs each S3 request and no credential reaches the node (H29 decision 23).
   **Opt-in for throughput:** a policy may set `node_credentials: scoped` — only an `admin` of the workspace may set it,
   audited (`backup.node_credentials_enabled`), and only on a destination whose provider can scope keys
   (`scoped_credential(prefix, ttl)`: B2 application keys with `namePrefix`, MinIO and Ceph bucket policies, AWS STS
   session policies) — and the node then gets a short-lived credential confined to the policy's prefix, delivered just
   in time to memory or tmpfs (H04 decision 12) and renewed before expiry. A provider that cannot scope keys never puts
   a credential on a node; the main bucket credential never does. Workspace endpoints must be public `https` (the
   `crates/outbound` `public` rule against SSRF); a self-hoster may allow private endpoints with
   `{"backups":{"allow_private_endpoints":true}}`.
7. **Health:** `check` (put/get/delete a probe object, versioning, object lock, clock skew) on create (failure
   refuses), daily when healthy, hourly when failing. Object lock ≥ the policy's daily keep earns an "immutable" badge;
   versioning off earns a recommendation.
8. **Defaults:** workspaces on Ever-managed capacity get the **platform destination** (operator buckets per region;
   H34 later), passed through at provider cost. A workspace on its own targets without a destination gets a node-local
   `backup-fs` destination and the condition `BackupNotOffsite` until it adds one (Q-H15-2).

### 3.3 What is backed up

9. **Methods** (drivers supply the operations; tools come from the source's own image, so versions always match):

| Source | Method | Stream or scratch |
|---|---|---|
| `postgres`, `ferretdb` (backend) | `pg_dump -Fc` per logical database + `pg_dumpall --globals-only --no-role-passwords` (H14 re-applies roles); `-Fd -j <n>` when `parallel_jobs > 1` | stream; `-Fd` needs scratch |
| `mysql`, `mariadb` | `mysqldump` / `mariadb-dump --single-transaction --routines --triggers --events --hex-blob` per database | stream |
| `valkey`, `redis`, `keydb`, `dragonfly` | `BGSAVE`, wait for `LASTSAVE` to change, read the snapshot file | stream |
| `mongodb` | `mongodump --archive --oplog` | stream |
| `clickhouse` | `BACKUP DATABASE <db> TO File('<scratch>')` per database | scratch |
| `libsql`, SQLite volumes | SQLite online backup (`sqlite3 <file> ".backup <scratch>"`, read-only open) | scratch |
| `volume` (H13) | H13 `snapshot` (native or archive) → `stream_out`; or `stop` → `stream_out`; or `online` `stream_out` (flagged not consistent) | stream |
| a stack process declared `role: database` (Compose import) | the engine's method against that process | as the engine |

10. **A database's data volume is never streamed `online`**; its logical method (or `stop`) is used. Bind mounts on own
    nodes are volumes here (H13). A policy covers all logical databases of an instance or a listed subset (H20 uses one
    policy per tenant database).

### 3.4 Running a backup

11. **Streaming, no temp disk by default.** The dump's stdout is cut into 16 MiB tar entries (`dump/<db>.part-00001`,
    …), each with a known size, so tar → zstd → age flows with one chunk in memory; ciphertext parts are uploaded as they
    fill (part size from the last backup's size, ≥ 16 MiB, ≤ 10,000 parts). Restore concatenates the entries in order.
    `workspace-export` gains a `Packer` (`new(recipients, out)`, `add_dir`, `add_stream(name, reader, chunk)`,
    `finish() → Manifest`); age carries several recipients natively, so `FORMAT`, `verify`, `reencrypt` and `unpack` do
    not change, and `pack` stays.
12. **Database runs are H19 system runs** of the source's image with `ever-backup-helper` mounted read-only (nodes:
    `/var/lib/ever-one/bin`; Kubernetes: an init container copies it from the runner image into an `emptyDir`), the
    presigned part URLs on stdin, and network = the environment's. **Volume runs** call H13's `stream_out` with
    `encrypt_to` and `upload` (additive `node-proto` fields): the agent writes the stream through `Packer` (same tar,
    zstd and age layers, manifest computed on the way) and uploads it, so plaintext never leaves the node. Methods that write files use a per-run `ever-scratch` directory sized by
    `BackupMethod::needs_scratch_bytes`, checked first (`ScratchSpaceLow` + event) and emptied in every outcome.
13. **`backups.run`** (H02; exclusivity `backup:<subject>`; refused while a restore holds `resource-lifecycle`):
    `admit` (destination healthy; ≤ 2 runs per node, ≤ 4 uploads per destination) → `presign` → `quiesce` (snapshot or
    stop; records what to resume) → `dump_pack_upload` (deadline = policy timeout, default 6 h) → `resume`
    (compensation: runs on success, failure, cancel and after a crash) → `complete` (One completes the multipart, HEADs
    the size) → `record` → `verify` → `copies` (children) → `retention` → `notify`. A failed upload aborts its
    multipart.
14. **Caps:** the helper gets at most `cpu_percent` (default 50 %) of the node's cores, `nice 10`, `ionice -c2 -n7`.
    Backups and test-restores on Ever-managed capacity are the workspace's machine time (H24).

### 3.5 Format, encryption, keys

15. **Every object is spec 019's format** (`tar+zstd+age/v1`) with roots `dump/` or `volume/` and `meta/backup.json`
    (source, engine, version, method, policy, databases, exact row counts for tables under 1 M rows, key counts).
16. **Keys:** one age X25519 key per workspace; rotation makes a new key for new backups and keeps old identities while
    their backups live. Modes: `ever` (default: One holds the identity sealed in `secrets-ever`; automatic verification
    and restore), `dual` (One + the customer's recipient), `customer` (the customer's recipient only: One cannot
    decrypt, verification is limited to ciphertext checks, restore asks for the identity and holds it in memory for that
    restore only; the console says "restore not tested").
17. **The destination describes itself:** `<prefix>/ever-backups/<workspace>/<resource>/<yyyy>/<mm>/<backup_id>.tar.zst.age`
    beside `<backup_id>.json` (sizes, SHA-256 of tar and ciphertext, recipient fingerprints, source), signed Ed25519
    with the installation's `ONE_BACKUP_SIGNING_KEY`. A restore needs only the bucket and an identity, and "attach
    existing bucket" rebuilds a destination's catalogue from the signed manifests (constitution III).

### 3.6 Proof

18. **Statuses:** `running` → `uploaded` (complete, size matches) → `verified` (One streams the object and runs
    `workspace-export::verify` in full: decryption, tar listing, count, bytes, both SHA-256 — spec 019's rule) →
    `restore-verified` (a test-restore passed); plus `failed`, `lost`, `expired`, `deleted`. **Only `verified` and
    `restore-verified` backups count** toward the recovery point, retention slots and proofs.
19. **Test-restore** (`backups.verify_restore`): a system run of the engine's image with `network: none` starts the
    engine on empty scratch, restores, and checks: exit 0, per-table row counts and key counts equal the manifest,
    databases present, `amcheck` on Postgres when available. Volumes: `stream_in` into a scratch volume, file count,
    bytes and per-file SHA-256 equal; an optional `verify_command` (e.g. `sqlite3 … 'PRAGMA integrity_check'`). The
    duration is recorded (measured restore time). Cadence: the first backup of a policy, then every 7 days. Place: the
    source's target when it has headroom (scratch ≥ 1.5 × size, the engine's minimum memory), else the workspace's
    verification target, else condition `RestoreTestSkipped`.
20. **Audit** (`backups.audit`, daily per destination): list the destination against the catalogue; a missing or
    resized object → `lost` + `backup.object_missing`; objects with a valid signed manifest but no row are "foreign",
    listed, never deleted; incomplete multiparts older than 24 h are aborted. Status comes from evidence at the
    destination, never from the exit code or status field of the tool that wrote it.
21. **Conditions** on the source: `BackupMissing` (no counted backup within the schedule interval + 2 h: 26 h for
    daily), `BackupUnproven` (no `restore-verified` within 8 days), `BackupNotOffsite`, `RestoreTestSkipped`. The
    resource page shows the recovery point and the last proven restore.
22. **`prove(resource, max_age = 24 h)`** returns a proof when a counted backup ≤ `max_age` and a `restore-verified`
    backup ≤ 8 days exist for the source (`customer` key mode: integrity suffices, the proof says so), or — for a
    database with PITR on — when H29 reports the archive healthy (`pg_stat_archiver`) and a base backup ≤ 26 h.
    Otherwise `NeedsBackup`: the caller starts `backups.run` (trigger `pre-change`) and waits for `verified`. The proof
    names the backup the change relies on; callers write it into their audit row.

### 3.7 Policies, schedules, retention

23. **Policy:** subject (+ optional database subset), method, cron schedule + IANA timezone, destination, `copies[]`,
    retention, key, consistency, verification cadence, timeout, enabled. **Default** for every new database (H14) and
    every volume marked `backup: true` (H13): daily at a time hashed into 01:00–05:00 workspace time, GFS 7 daily / 4
    weekly / 6 monthly / 0 yearly, `min_keep` 3, weekly test-restore, the workspace's default destination.
24. **Schedules** use H19's cron grammar and occurrence semantics (`crates/contracts/schedule`) but are **run by One**,
    because a run needs presigned URLs and verification from One (H19 runs user jobs on the target instead).
    `enqueue_job_once` with `backup:<policy>:<occurrence>` prevents duplicates; after a control-plane outage a missed
    occurrence runs once if within 6 h, else it is recorded `missed`.
25. **Retention** per (policy, destination): keep the newest `min_keep` counted backups, then the newest counted backup
    in each of the last N days, ISO weeks, months and years (policy timezone); never the newest `restore-verified`;
    `legal_hold` blocks deletion; optional `max_total_gib` prunes the oldest beyond `min_keep` and alerts when
    `min_keep` alone exceeds it; destination object lock defers deletion. Uncounted backups go after 7 days.
26. **Final backups:** deleting a data-bearing resource (H01 decision 11) takes a `final` backup kept 30 days (spec 019's
    default retention), restorable into a new resource after the source is gone.

### 3.8 Copies

27. **`copies[]`:** after `verified`, `backups.copy` copies **ciphertext only** (server-side `UploadPartCopy` on one
    endpoint; otherwise streamed through the One worker, bounded memory), checks the ciphertext SHA-256 and applies the
    copy's own retention. Copy destinations must be within the workspace's allowed residency codes.

### 3.9 Restore

28. **Modes:** `new` (a new resource of the same engine, same or newer major for logical methods, any target; optional
    `swap` re-points H09 references), `in-place` (an automatic `undo` backup first unless a typed override; the
    referencing resources are stopped through H03 `apply` and restarted), `selective` (chosen logical databases), and
    `external` (import: an upload ≤ 20 GiB through a presigned upload, an https URL fetched under `crates/outbound`
    `public`, or an object at a destination; Postgres custom/directory/plain SQL, MySQL SQL, snapshot files, MongoDB
    archives, ClickHouse backups, tar for volumes; gz/zst accepted).
29. **Plain SQL imports are scanned:** psql meta-commands (`\!`, `\o |`, `\copy … program`), `COPY … PROGRAM`,
    `ALTER SYSTEM`, untrusted procedural languages and role creation are refused, naming the line; `--no-owner` remaps
    ownership to the `owner` role.
30. **Volumes** restore into a new volume, or in place: stop the consumers, keep the old content as an H13 snapshot for
    24 h, `stream_in`, start.
31. **Download:** a presigned GET of the ciphertext (1 h, audited); `reencrypt` to an age recipient the user gives (spec
    019's hand-over) then download; the CLI decrypts locally with `--identity`. **Plaintext is never at rest in One.**
32. **`backups.restore`** (exclusivity `resource-lifecycle`, refused during a deploy). In-place restore on a protected
    environment needs an approval (H23).

### 3.10 One's own backup

33. **H15 owns the `instance` source** — the mechanism and its content: One's database dump, the
    config manifest, the `storage-fs` tree, and the seal keys only as a separate object for an operator-held second
    recipient (`include_seal_keys`, Q-H15-5); `ever-one backups instance restore` restores it into an empty Postgres.
    It runs with this machinery on the One worker rather than a target: `pg_dump` with one connection (the fleet's
    `pg` is near its connection budget), streamed per decision 11, to the instance destination.
    **H35 wraps it without a second mechanism**: the installer's defaults, the recovery key pair as that second
    recipient, the pre-upgrade backup and proof (decision 34), and `ever-one restore` onto a fresh server (H35
    decisions 15–17).
    Unless the operator sets `verify: integrity-only`, One adds its own instance-verification recipient beside the
    operator's, so the archive can be verified and test-restored; that identity is sealed with the key ring the archive
    contains, so it reveals nothing One does not hold (aligned with Q-H35-3).
34. **Instance proof:** test-restores run on the configured `verify_target` (any target with one-off jobs, H19) into a
    scratch Postgres, never on the fleet's `pg`; checks: migrations head and per-schema row counts equal the manifest.
    H35's upgrade calls `prove(instance, 1 h)` and stops without it.

### 3.11 Events

35. **Events** (H17's `backups` category; H36 exposes them as webhooks): `backup.succeeded` (off by default),
    `backup.failed`, `backup.missing` (`BackupMissing` raised, including skipped occurrences),
    `backup.verification_failed` (`level: integrity | restore`), `restore.succeeded`, `restore.failed`; added by this
    spec: `backup.object_missing`, `backup.destination_unhealthy`, `backup.not_offsite`, `backup.instance_failed`
    (operators). Fields: resource, policy, destination name, error class, backup id; never a secret, an object URL or
    a presigned link.

### 3.12 Surfaces (constitution IX)

36. **Actions** (`backups.*`): `destinations.create|update|delete|check|attach`, `keys.rotate|set_recipient`,
    `policies.create|update|delete`, `run`, `list`, `get`, `verify`, `restore`, `import`, `download`,
    `legal_hold.set|clear`, `delete`. Destructive: `restore` (in place), `delete`, `destinations.delete`.
37. **Permissions:** `backups:read`, `backups:write`, `backups:restore`, `backups:download`, `backups:delete`,
    `backups:destinations` (admins by default). Topic `backups`: `id, subject_id, status, trigger, bytes, started_at,
    finished_at, verified_at, restore_verified_at`.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/backup` | T1 | new: `BackupDestination`, `BackupDestinations`, `BackupSources`, `BackupProofs`, signed manifest, events, destination conformance |
| `crates/contracts/workspace-export` | T1 | `Packer` (several recipients, streamed entries); format and existing calls unchanged |
| `crates/contracts/node-proto` | T1 | `volume.stream_out|stream_in` gain `encrypt_to`, `upload`, `identity_ref` (additive) |
| `crates/s3` | T2 | new: the S3 client moved out of `provisioner/src/archive.rs` |
| `crates/backup-helper` | T2 | new: `ever-backup-helper` (`dump`, `restore`, `verify-restore`) |
| `crates/plugins/backups` | T4 | new: `p_backups`, programs, actions, HTTP, topic, schedules |
| `crates/plugins/backup-{s3,fs,sftp,fake}` | T4 | new destination providers |
| `crates/plugins/provisioner` | T4 | uses `crates/s3` (no behaviour change) |
| `packages/plugins/backups` | — | Backups tab on resources, Destinations and Keys settings, restore and import dialogs |

## 5. CLI

`ever-one backups destinations add <name> --preset r2 --bucket b [--endpoint …] [--region …]`, `… check|attach|rm`,
`ever-one backups policy set <resource> --schedule "17 3 * * *" --tz Europe/Berlin --keep daily=7,weekly=4,monthly=6
[--copy <dest>]`, `ever-one backups run|list <resource>`, `ever-one backups verify <backup>`, `ever-one backups restore
<backup> --new <name> | --in-place [--databases a,b]`, `ever-one backups import <resource|--new name> <file|url>`,
`ever-one backups download <backup> [--identity key.txt | --recipient age1…]`, `ever-one backups restore --from
s3://bucket/key --identity key.txt [--to <database url | directory>]` (offline). One's own restore is H35's
`ever-one restore`.

## 6. Acceptance criteria

- **A-H15-1** The destination conformance suite passes on `backup-fake`, `backup-fs`, the in-repo S3 double and a real
  S3-compatible server in `s3-sandbox`; the live tier runs it against R2, B2 and Hetzner Object Storage.
- **A-H15-2** Every engine method backs up and test-restores seeded data on `node-sandbox` with equal row and key
  counts; Postgres also on `kube-sandbox`; a 2 GiB streamed dump uses no scratch and < 64 MiB helper memory.
- **A-H15-3** One flipped byte anywhere in an object, or a truncation, fails `verified`; control: the intact object
  passes.
- **A-H15-4** Only counted backups advance the recovery point and satisfy `prove` (property test over random status
  sequences); an H29 physical proof is accepted only with a healthy archive.
- **A-H15-5** The audit marks a deleted object `lost`, moves the recovery point back, emits the event, aborts stale
  multiparts and never deletes a foreign object.
- **A-H15-6** `stop` consistency restarts every stopped process after a crash at each step (H02 harness).
- **A-H15-7** No credential, identity, presigned URL or plaintext dump in One's database, logs, events, program state or
  a node's disk outside an emptied scratch directory (planted-value scan with a known-bad control); `scoped_credential`
  keys cannot read outside their prefix (S3 double policy test).
- **A-H15-8** GFS selection matches a 400-day simulated history (fake clock); the newest `restore-verified` and held
  backups survive; object-locked objects are deferred.
- **A-H15-9** A control-plane outage across an occurrence runs it once within 6 h, else `missed`; two workers never run
  one occurrence twice.
- **A-H15-10** Restore `new` + `swap`, `in-place` with an undo backup, `selective`, and volume restore each end with
  equal content; in-place on a protected environment waits for approval.
- **A-H15-11** Each dangerous directive of decision 29 is refused, naming the line; a clean dump imports.
- **A-H15-12** Copies are ciphertext-only (the copier holds no identity) and refused outside residency.
- **A-H15-13** In `customer` mode One cannot decrypt (attempt fails); restore with the identity works; nothing of the
  identity persists.
- **A-H15-14** The offline restore works with One's database absent; a tampered manifest fails its signature check.
- **A-H15-15** The `instance` subject round-trips through H35's restore on a fresh Postgres; `prove(instance, 1 h)` gates
  an upgrade.
- **A-H15-16** Each event of decision 35 is emitted by its scenario with only allow-listed fields.
- **A-H15-17** Every action is on REST, CLI, MCP and console (surface-parity test).
- **A-H15-18** A backup on a loaded node stays within `cpu_percent` of the cores and runs at `nice 10` / idle-class IO
  (sandbox measurement over the run); the workload's request latency stays within 20 % of an idle baseline, while an
  uncapped helper (test flag) is the control.
- **A-H15-19** A daily policy with no counted backup for 26 h raises `BackupMissing` and emits its event once (fake
  clock); the history lists every run with status and size; a counted backup clears the condition.

## 8. Not in this spec

WAL archiving, base backups and point-in-time restore (H29); volume snapshot mechanics (H13); notification channels
(H17); object storage as a product (H34); the installer's instance-backup defaults, the recovery key and the fresh-host
`ever-one restore` that wrap the `instance` source (H35);
FTPS and WebDAV destinations (later provider plugins; the contract is ready); Kubernetes etcd backups (H28, using these
destinations); VM and block-volume snapshots (H32); the edge's certificate store (nothing to back up: ACME certificates
are re-issued and custom ones are sealed in One's database).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H15-1 | Price of the platform destination | Passed through at provider cost. |
| Q-H15-2 | Own targets with no destination | Node-local backups + `BackupNotOffsite` until one is added. |
| Q-H15-3 | Key custody default | `ever`, so verification and restore are automatic; `dual` and `customer` opt-in. |
| Q-H15-4 | Test-restore cadence | First backup of a policy, then weekly. |
| Q-H15-5 | Seal keys in the instance backup (Q-H35-3) | Included, as H35 decides; the archive goes to the operator's recipients plus One's verification recipient. |
| Q-H15-6 | Default retention | GFS 7/4/6/0, `min_keep` 3. |
| Q-H15-7 | Overriding the backups-first gate | Typed override on non-protected environments only, audited. |
| Q-H15-8 | Integrity verification, which streams every object back (egress at some providers) | Every backup up to 200 GiB; larger ones are verified with the weekly test-restore. |
| Q-H15-9 | Credentials on nodes for H29's WAL archiving | None by default: H29's archive gateway, One signs each request; short-lived prefix-scoped keys only as a per-policy opt-in by an admin (audited) where the provider can scope keys; never the main credential. |

## 10. Constitution check

I (a plugin; destinations behind a contract with real providers and a fake; sources through registries) ✓ · II
(`russh` Apache-2.0; nothing else new is linked; dump tools are the engines' own) ✓ · III (plaintext never at rest;
self-describing signed destinations; offline restore) ✓ · IV (topic, conditions, program timelines) ✓ · V (catalogue
lists on the seeded corpus) ✓ · VI ✓ · VII (A-H15-1…17 with controls; `s3-sandbox`) ✓ · VIII (self-host:
`backup-fs` needs nothing new) ✓ · IX (decision 36) ✓ · X ✓ · XII ✓ · XIII (D-H0) ✓.
