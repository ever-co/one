-- Watches are per team (spec 005): each team that connects a GitLab project adds its
-- own hook (its own secret; the watch id is in the hook URL) and reads HEAD and diffs with a token
-- of one of its own members. Keyed by GitLab's stable project id; `path` follows renames. Rows
-- from before this change have no team and are never read.
ALTER TABLE p_vcs_gitlab.watches ADD COLUMN IF NOT EXISTS id TEXT;
ALTER TABLE p_vcs_gitlab.watches ADD COLUMN IF NOT EXISTS workspace_id TEXT
    REFERENCES one_workspaces(id) ON DELETE CASCADE;
UPDATE p_vcs_gitlab.watches SET id = 'legacy-' || md5(path) WHERE id IS NULL;
ALTER TABLE p_vcs_gitlab.watches ALTER COLUMN id SET NOT NULL;
ALTER TABLE p_vcs_gitlab.watches DROP CONSTRAINT IF EXISTS watches_pkey;
ALTER TABLE p_vcs_gitlab.watches ADD CONSTRAINT watches_pkey PRIMARY KEY (id);
CREATE UNIQUE INDEX IF NOT EXISTS watches_team_project
    ON p_vcs_gitlab.watches (workspace_id, project_id);
CREATE INDEX IF NOT EXISTS watches_team_path ON p_vcs_gitlab.watches (workspace_id, lower(path));
CREATE INDEX IF NOT EXISTS watches_account ON p_vcs_gitlab.watches (account_id);
-- Deliveries are kept for GitLab's retry window, then pruned.
CREATE INDEX IF NOT EXISTS deliveries_received ON p_vcs_gitlab.deliveries (received_at);
