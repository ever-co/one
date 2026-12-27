-- Per-ref previews (D17, R151), step 1 of 2 (expand): a deployment and the pointer it moves name
-- a ref key; '' is the environment itself.
ALTER TABLE p_deployments.deployments ADD COLUMN IF NOT EXISTS ref_key TEXT NOT NULL DEFAULT '';
ALTER TABLE p_deployments.pointers    ADD COLUMN IF NOT EXISTS ref_key TEXT NOT NULL DEFAULT '';
CREATE UNIQUE INDEX IF NOT EXISTS pointers_alias ON p_deployments.pointers (project_id, env, ref_key);
CREATE INDEX IF NOT EXISTS deployments_alias
    ON p_deployments.deployments (project_id, env, ref_key, created_at DESC);
