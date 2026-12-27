-- Spec 036 / H15 plan §1: the backups catalogue. `credentials_sealed` and `identity_sealed` are
-- sealed columns (the plugin's `sealed_columns`); nothing else here holds a secret.

CREATE TABLE p_backups.destinations (
  id TEXT PRIMARY KEY,                           -- bkd_<ulid>
  workspace_id TEXT,                             -- NULL: a platform destination
  name TEXT NOT NULL,
  provider TEXT NOT NULL CHECK (provider IN ('s3', 'fs', 'sftp', 'fake')),
  preset TEXT,
  endpoint TEXT,
  region TEXT,
  bucket TEXT,
  prefix TEXT NOT NULL DEFAULT '',
  path_style BOOLEAN NOT NULL DEFAULT true,
  residency_code TEXT NOT NULL DEFAULT '*',
  credentials_sealed TEXT,
  credentials_ref TEXT,
  versioning TEXT,
  object_lock_days INT,
  health TEXT NOT NULL DEFAULT 'unknown' CHECK (health IN ('unknown', 'healthy', 'failing')),
  last_checked_at TIMESTAMPTZ,
  last_error TEXT,
  created_by TEXT,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  deleted_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX destinations_name ON p_backups.destinations (coalesce(workspace_id, ''), lower(name))
  WHERE deleted_at IS NULL;

CREATE TABLE p_backups.keys (
  id TEXT PRIMARY KEY,                           -- bkk_<ulid>
  workspace_id TEXT,                             -- NULL: the instance-verification key
  mode TEXT NOT NULL CHECK (mode IN ('ever', 'dual', 'customer')),
  recipients TEXT[] NOT NULL,
  identity_sealed TEXT,
  state TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active', 'retired')),
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  retired_at TIMESTAMPTZ
);
-- One active key per workspace (decision 16: rotation retires the old one).
CREATE UNIQUE INDEX keys_active ON p_backups.keys (coalesce(workspace_id, '')) WHERE state = 'active';

CREATE TABLE p_backups.policies (
  id TEXT PRIMARY KEY,                           -- bkp_<ulid>
  workspace_id TEXT,
  subject_kind TEXT NOT NULL CHECK (subject_kind IN ('database', 'volume', 'stack-process', 'instance')),
  subject_id TEXT NOT NULL,
  databases TEXT[],                              -- NULL: every logical database
  method TEXT NOT NULL,
  schedule TEXT NOT NULL,
  timezone TEXT NOT NULL DEFAULT 'UTC',
  destination_id TEXT NOT NULL REFERENCES p_backups.destinations (id),
  copies JSONB NOT NULL DEFAULT '[]',
  retention JSONB NOT NULL,                      -- {min_keep, daily, weekly, monthly, yearly, max_total_gib}
  consistency TEXT NOT NULL DEFAULT 'auto' CHECK (consistency IN ('auto', 'snapshot', 'stop', 'online')),
  verify JSONB NOT NULL DEFAULT '{"restore_every_days":7}',
  parallel_jobs INT NOT NULL DEFAULT 1,
  timeout_s INT NOT NULL DEFAULT 21600,
  cpu_percent INT NOT NULL DEFAULT 50,
  key_id TEXT REFERENCES p_backups.keys (id),
  enabled BOOLEAN NOT NULL DEFAULT true,
  node_credentials TEXT NOT NULL DEFAULT 'none' CHECK (node_credentials IN ('none', 'scoped')),
  created_by TEXT,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX policies_subject ON p_backups.policies (subject_id);
CREATE INDEX policies_destination ON p_backups.policies (destination_id);

CREATE TABLE p_backups.backups (
  id TEXT PRIMARY KEY,                           -- bk_<ulid>
  workspace_id TEXT,
  policy_id TEXT,
  subject_kind TEXT NOT NULL,
  subject_id TEXT NOT NULL,
  subject JSONB NOT NULL,
  trigger TEXT NOT NULL CHECK (trigger IN ('schedule', 'manual', 'pre-change', 'undo', 'final', 'api')),
  occurrence TIMESTAMPTZ,
  status TEXT NOT NULL CHECK (status IN ('running', 'uploaded', 'verified', 'restore-verified', 'failed', 'lost', 'expired', 'deleted')),
  destination_id TEXT NOT NULL,
  object_key TEXT,
  manifest_key TEXT,
  key_id TEXT,
  bytes_plain BIGINT,
  bytes_cipher BIGINT,
  file_count BIGINT,
  sha256_tar TEXT,
  sha256_cipher TEXT,
  metadata JSONB,
  legal_hold BOOLEAN NOT NULL DEFAULT false,
  program_id TEXT,
  error TEXT,
  started_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  finished_at TIMESTAMPTZ,
  verified_at TIMESTAMPTZ,
  restore_verified_at TIMESTAMPTZ,
  deleted_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX backups_occurrence ON p_backups.backups (policy_id, occurrence) WHERE trigger = 'schedule';
CREATE INDEX backups_subject ON p_backups.backups (subject_id, started_at DESC);
CREATE INDEX backups_destination ON p_backups.backups (destination_id) WHERE deleted_at IS NULL;

CREATE TABLE p_backups.copies (
  backup_id TEXT REFERENCES p_backups.backups (id),
  destination_id TEXT,
  object_key TEXT NOT NULL,
  status TEXT NOT NULL,
  sha256_cipher TEXT,
  copied_at TIMESTAMPTZ,
  deleted_at TIMESTAMPTZ,
  PRIMARY KEY (backup_id, destination_id)
);

CREATE TABLE p_backups.verifications (
  id TEXT PRIMARY KEY,
  backup_id TEXT NOT NULL,
  level TEXT NOT NULL CHECK (level IN ('integrity', 'restore')),
  status TEXT NOT NULL,
  target_id TEXT,
  checks JSONB,
  duration_ms BIGINT,
  error TEXT,
  started_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  finished_at TIMESTAMPTZ
);
CREATE INDEX verifications_backup ON p_backups.verifications (backup_id, started_at DESC);

CREATE TABLE p_backups.restores (
  id TEXT PRIMARY KEY,
  backup_id TEXT,
  source TEXT NOT NULL,
  mode TEXT NOT NULL CHECK (mode IN ('new', 'in-place', 'selective', 'external')),
  target_resource_id TEXT,
  undo_backup_id TEXT,
  status TEXT NOT NULL,
  program_id TEXT,
  requested_by TEXT NOT NULL,
  started_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  finished_at TIMESTAMPTZ,
  error TEXT
);
