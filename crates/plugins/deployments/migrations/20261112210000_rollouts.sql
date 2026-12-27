-- Spec 024 / H03 decision 13: the rollout of a resource's release onto its target is a deployment
-- row too (`target = tgt_…`, `release_id`). `resource_id` marks such a row (a Zero render's row
-- has none), `program_id` is the durable program carrying it out, and `message` is why it
-- failed, in words for a person. Expand only.
ALTER TABLE p_deployments.deployments ADD COLUMN IF NOT EXISTS resource_id TEXT;
ALTER TABLE p_deployments.deployments ADD COLUMN IF NOT EXISTS program_id TEXT;
ALTER TABLE p_deployments.deployments ADD COLUMN IF NOT EXISTS message TEXT;
CREATE INDEX IF NOT EXISTS deployments_resource
    ON p_deployments.deployments (resource_id, ready_at DESC) WHERE resource_id IS NOT NULL;
