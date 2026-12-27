# Plan H15: backups and restore

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model (`p_backups`, migrations owned by the `backups` plugin)

```sql
CREATE TABLE p_backups.destinations (
  id TEXT PRIMARY KEY, workspace_id TEXT,        -- bkd_<ulid>; NULL workspace = platform destination
  name TEXT NOT NULL, provider TEXT NOT NULL CHECK (provider IN ('s3','fs','sftp','fake')),
  preset TEXT, endpoint TEXT, region TEXT, bucket TEXT, prefix TEXT NOT NULL DEFAULT '',
  path_style BOOLEAN NOT NULL DEFAULT true, residency_code TEXT NOT NULL DEFAULT '*',
  credentials_sealed TEXT, credentials_ref TEXT,
  versioning TEXT, object_lock_days INT,
  health TEXT NOT NULL DEFAULT 'unknown' CHECK (health IN ('unknown','healthy','failing')),
  last_checked_at TIMESTAMPTZ, last_error TEXT,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), deleted_at TIMESTAMPTZ
);
CREATE TABLE p_backups.keys (
  id TEXT PRIMARY KEY, workspace_id TEXT,        -- bkk_<ulid>; NULL = the instance-verification key
  mode TEXT NOT NULL CHECK (mode IN ('ever','dual','customer')),
  recipients TEXT[] NOT NULL, identity_sealed TEXT,
  state TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active','retired')),
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), retired_at TIMESTAMPTZ
);
CREATE TABLE p_backups.policies (
  id TEXT PRIMARY KEY, workspace_id TEXT,        -- bkp_<ulid>
  subject_kind TEXT NOT NULL CHECK (subject_kind IN ('database','volume','stack-process','instance')),
  subject_id TEXT NOT NULL, databases TEXT[],    -- NULL = every logical database
  method TEXT NOT NULL, schedule TEXT NOT NULL, timezone TEXT NOT NULL DEFAULT 'UTC',
  destination_id TEXT NOT NULL REFERENCES p_backups.destinations(id), copies JSONB NOT NULL DEFAULT '[]',
  retention JSONB NOT NULL,                      -- {min_keep, daily, weekly, monthly, yearly, max_total_gib}
  consistency TEXT NOT NULL DEFAULT 'auto' CHECK (consistency IN ('auto','snapshot','stop','online')),
  verify JSONB NOT NULL DEFAULT '{"restore_every_days":7}', parallel_jobs INT NOT NULL DEFAULT 1,
  timeout_s INT NOT NULL DEFAULT 21600, cpu_percent INT NOT NULL DEFAULT 50,
  key_id TEXT REFERENCES p_backups.keys(id), enabled BOOLEAN NOT NULL DEFAULT true,
  node_credentials TEXT NOT NULL DEFAULT 'none' CHECK (node_credentials IN ('none','scoped')), -- spec decision 6
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE p_backups.backups (
  id TEXT PRIMARY KEY, workspace_id TEXT, policy_id TEXT,     -- bk_<ulid>
  subject_kind TEXT NOT NULL, subject_id TEXT NOT NULL, subject JSONB NOT NULL,
  trigger TEXT NOT NULL CHECK (trigger IN ('schedule','manual','pre-change','undo','final','api')),
  occurrence TIMESTAMPTZ,
  status TEXT NOT NULL CHECK (status IN ('running','uploaded','verified','restore-verified','failed','lost','expired','deleted')),
  destination_id TEXT NOT NULL, object_key TEXT, manifest_key TEXT, key_id TEXT,
  bytes_plain BIGINT, bytes_cipher BIGINT, file_count BIGINT, sha256_tar TEXT, sha256_cipher TEXT, metadata JSONB,
  legal_hold BOOLEAN NOT NULL DEFAULT false, program_id TEXT, error TEXT,
  started_at TIMESTAMPTZ NOT NULL DEFAULT now(), finished_at TIMESTAMPTZ,
  verified_at TIMESTAMPTZ, restore_verified_at TIMESTAMPTZ, deleted_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX backups_occurrence ON p_backups.backups (policy_id, occurrence) WHERE trigger = 'schedule';
CREATE INDEX backups_subject ON p_backups.backups (subject_id, started_at DESC);
CREATE TABLE p_backups.copies (backup_id TEXT REFERENCES p_backups.backups(id), destination_id TEXT,
  object_key TEXT NOT NULL, status TEXT NOT NULL, sha256_cipher TEXT, copied_at TIMESTAMPTZ, deleted_at TIMESTAMPTZ,
  PRIMARY KEY (backup_id, destination_id));
CREATE TABLE p_backups.verifications (id TEXT PRIMARY KEY, backup_id TEXT NOT NULL,
  level TEXT NOT NULL CHECK (level IN ('integrity','restore')), status TEXT NOT NULL, target_id TEXT,
  checks JSONB, duration_ms BIGINT, error TEXT, started_at TIMESTAMPTZ NOT NULL DEFAULT now(), finished_at TIMESTAMPTZ);
CREATE TABLE p_backups.restores (id TEXT PRIMARY KEY, backup_id TEXT, source TEXT NOT NULL,
  mode TEXT NOT NULL CHECK (mode IN ('new','in-place','selective','external')),
  target_resource_id TEXT, undo_backup_id TEXT, status TEXT NOT NULL, program_id TEXT, requested_by TEXT NOT NULL,
  started_at TIMESTAMPTZ NOT NULL DEFAULT now(), finished_at TIMESTAMPTZ, error TEXT);
```

`credentials_sealed` and `identity_sealed` are in `sealed_columns()`.

## 2. Contracts and crates

- `crates/contracts/backup`: `trait BackupDestination` (spec decision 2), `UploadPlan { PartUrls { first, batch }
  | LocalPath }`, `ScopedCredential { access_key, secret_ref, prefix, expires_at }`, `BackupSources` (sources return
  H14's `BackupMethod`s or a volume/instance method), `BackupProofs` (`prove`, plus `PhysicalProofs` that H29 fills),
  `SignedManifest` (serde + Ed25519), events, destination conformance (probe, multipart of 3 × 5 MiB + tail, range read,
  list, delete, copy, abort, incomplete listing, scoped credential confinement when offered).
- `crates/s3`: the code of `provisioner/src/archive.rs` with a public API; the provisioner re-imports it.
- `workspace-export::Packer`: streaming writer over the existing tar → zstd → age layers; `pack` becomes
  `Packer::new(&[recipient], out).add_dir(..)…finish()`. `verify` and `unpack` already stream, so restores
  concatenate `*.part-NNNNN` entries in order through a pipe.
- `crates/backup-helper` (`ever-backup-helper`): `dump` (reads a JSON plan + part URLs on stdin, runs the engine's
  `Cli` ops, chunks stdout into 16 MiB entries, packs, PUTs parts with retries, prints the manifest), `restore`,
  `verify-restore` (start the engine on scratch, restore, run checks). Static musl build in the image pipeline; shipped
  in the agent image and the runner image.

## 3. Programs (H02)

| Program | Steps (spec decision) |
|---|---|
| `backups.run` | 13 |
| `backups.verify` | `get_range` stream → `workspace-export::verify` → record (18) |
| `backups.verify_restore` | `place` (headroom) → system run `verify-restore` (or `stream_in` for volumes) → record → clean (19) |
| `backups.copy` | `copy_from` or stream → SHA-256 → record (27) |
| `backups.prune` | GFS selection per (policy, destination) → delete object + manifest → `expired` (25) |
| `backups.audit` | daily per destination: list vs catalogue → `lost` / foreign / abort stale multiparts (20) |
| `backups.destination_check` | daily; hourly while failing (7) |
| `backups.restore` | `prove` (undo, in place) → `quiesce` (stop referencing resources) → restore run → `checks` → `resume` → `swap` (H09) (28–32) |
| `backups.instance` | worker-side `pg_dump` (one connection) → `Packer` → upload with One's own credentials → verify → `verify_restore` on `verify_target` (33–34) |

Schedules: `backups.tick` (H19 `CronSchedule` `* * * * *`) enqueues due `backups.run` with `enqueue_job_once(dedupe =
backup:<policy>:<occurrence>)`; `backups.watch` hourly sets `BackupMissing` and `BackupUnproven`.

## 4. Target integration

- Nodes: database runs are H19 system runs (helper mounted from `/var/lib/ever-one/bin`, environment network for dumps,
  `none` for verification, part URLs on stdin, never argv or env). Volume runs call H13's `volume.stream_out` with
  `encrypt_to` (recipients) and `upload` (part URLs); restores call `volume.stream_in` with a presigned GET and an
  `identity_ref` the agent resolves just in time.
- Kubernetes: a `Job` per run with an init container copying the helper into an `emptyDir`; scratch as a generic
  ephemeral volume; `VolumeSnapshot` through H13 for `snapshot` consistency.
- `stop` consistency scales consumers to zero through H03 `apply` with a temporary generation; `resume` restores the
  previous generation.

## 5. Frontend

`packages/plugins/backups`: a Backups tab contributed to database and volume pages (recovery point, last proven restore,
history with status chips and durations, run now, restore, download, policy editor with a GFS preview, H29's archive
window when present); workspace settings Destinations (presets, check, health, immutable badge, node-credential flag)
and Backup keys (mode, recipients, rotate); restore and import dialogs with scan results. Live via topic `backups`.

## 6. Tests

Unit: GFS selection (400-day simulations), manifest signing, SQL scanner corpus, part sizing, chunked streaming
round-trip. Integration (real Postgres): programs under crash injection, schedule dedupe, proofs property test,
secret-at-rest scan. `s3-sandbox`: the in-repo S3 double (`crates/provisioner-mocks`) and a SeaweedFS
(Apache-2.0) container as a real S3 implementation. Node and kube sandboxes for engine methods and volume consistency.
Live tier: R2, B2, Hetzner Object Storage (real account credentials).

## 7. Phases

1. Contracts, `crates/s3` move, `Packer`, `backup-fake`, `backup-fs`, `backup-s3` + conformance.
2. `backups` plugin: destinations, keys, policies, streamed Postgres runs through the helper, integrity verification,
   `BackupProofs` (unblocks H14 phase 5 and H35).
3. Test-restore, audit, conditions, retention, missed schedules, events.
4. Restore (new, in place, selective, swap), import with the scanner, download/re-encrypt, offline restore.
5. Volumes through H13 streams, the other engines' methods, copies, `scoped_credential`, `backup-sftp`.
6. The `instance` subject's machinery with H35; console; docs `docs/platform/backups.md` (new).
