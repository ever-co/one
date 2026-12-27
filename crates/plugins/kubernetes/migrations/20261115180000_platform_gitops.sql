-- Platform `GitOps` targets (spec 028 / H07 decision 30): staff attach one with a repository
-- connection of their own workspace, so the target (platform scope, `workspace_id` NULL) records
-- which workspace's connection writes to it. NULL = the target's own workspace.
ALTER TABLE p_kubernetes.gitops_targets ADD COLUMN IF NOT EXISTS connection_workspace_id TEXT;

-- A platform target's name is unique among platform targets (the workspace index leaves NULLs
-- apart).
CREATE UNIQUE INDEX IF NOT EXISTS gitops_targets_platform_name
    ON p_kubernetes.gitops_targets (name) WHERE workspace_id IS NULL AND deleted_at IS NULL;
