-- The target's own reference for a deployment's work (a task id), so a cancel can stop it.
ALTER TABLE p_deployments.deployments ADD COLUMN IF NOT EXISTS job TEXT;
