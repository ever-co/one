-- Hosts are reserved per project environment, unique across the installation: a slug is unique
-- per team only, so two teams (or `shop` preview and `shop-preview` production) may want the same
-- name; the second gets a stable suffixed one.
CREATE TABLE IF NOT EXISTS p_hosting_local.hosts (
    project_id TEXT NOT NULL,
    env        TEXT NOT NULL,
    host       TEXT NOT NULL UNIQUE,
    PRIMARY KEY (project_id, env)
);
INSERT INTO p_hosting_local.hosts (project_id, env, host)
    SELECT project_id, env, host FROM p_hosting_local.sites ON CONFLICT DO NOTHING;
