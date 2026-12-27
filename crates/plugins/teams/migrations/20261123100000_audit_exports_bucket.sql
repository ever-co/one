-- Spec 044 / H23 decision 24: a team's own S3-compatible bucket as its audit export's
-- destination. `destination` names the bucket (`{"kind": "s3", "endpoint", "region", "bucket",
-- "prefix", "path_style", "access_key_id"}`); the secret access key is kept apart, sealed under
-- the export's row, and is never shown again.
ALTER TABLE p_teams.audit_exports ADD COLUMN IF NOT EXISTS secret_sealed TEXT;
