-- Spec 031 (H10): the pre-deploy snapshots a deployment took, so a rollback
-- "with data" restores them. Expand-only.
ALTER TABLE p_deployments.deployments ADD COLUMN IF NOT EXISTS snapshots JSONB NOT NULL DEFAULT '[]';
