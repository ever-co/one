-- A repository may back a project in more than one workspace: whoever imports a repo first must
-- not lock every other team out of it (nor learn that it is connected elsewhere).
DROP INDEX IF EXISTS p_projects.projects_one_repo;
CREATE UNIQUE INDEX IF NOT EXISTS projects_one_repo_per_workspace
    ON p_projects.projects (workspace_id, provider, lower(owner), lower(repo));

-- When the reconciler last looked at a watch, so every pass starts with the least recently checked
-- (in-sync watches never change `updated_at`).
ALTER TABLE p_projects.watches ADD COLUMN IF NOT EXISTS checked_at TIMESTAMPTZ;
CREATE INDEX IF NOT EXISTS watches_checked ON p_projects.watches (checked_at NULLS FIRST)
    WHERE status = 'active';
