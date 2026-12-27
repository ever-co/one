-- Hosts are reserved per project environment, unique across the installation (slugs are unique
-- per team only); custom domains remember their team, so one team's events never touch another's.
CREATE TABLE IF NOT EXISTS p_hosting.hosts (
    project_id TEXT NOT NULL,
    env        TEXT NOT NULL,
    host       TEXT NOT NULL UNIQUE,
    PRIMARY KEY (project_id, env)
);
ALTER TABLE p_hosting.domains ADD COLUMN IF NOT EXISTS workspace_id TEXT;
