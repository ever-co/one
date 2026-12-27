-- Stacks (spec 032 / H11 decision 12): a stack's build starts one build per distinct build context
-- of its Compose file; each part names the stack's build and the processes it makes the image of.

ALTER TABLE p_builds.builds ADD COLUMN IF NOT EXISTS parent_id TEXT;
ALTER TABLE p_builds.builds ADD COLUMN IF NOT EXISTS processes TEXT[] NOT NULL DEFAULT '{}';
CREATE INDEX IF NOT EXISTS builds_parent ON p_builds.builds (parent_id) WHERE parent_id IS NOT NULL;
