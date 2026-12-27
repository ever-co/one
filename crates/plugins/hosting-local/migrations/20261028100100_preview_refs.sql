-- Per-ref previews (D17, R151), step 1 of 2 (expand): as in `hosting`. `sites.host` stays unique,
-- because the proxy finds a site by its host.
ALTER TABLE p_hosting_local.hosts   ADD COLUMN IF NOT EXISTS ref_key TEXT NOT NULL DEFAULT '';
ALTER TABLE p_hosting_local.sites   ADD COLUMN IF NOT EXISTS ref_key TEXT NOT NULL DEFAULT '';
ALTER TABLE p_hosting_local.renders ADD COLUMN IF NOT EXISTS ref_key TEXT NOT NULL DEFAULT '';
ALTER TABLE p_hosting_local.sites   ADD COLUMN IF NOT EXISTS last_deployed_at TIMESTAMPTZ NOT NULL DEFAULT now();
CREATE UNIQUE INDEX IF NOT EXISTS hosts_alias ON p_hosting_local.hosts (project_id, env, ref_key);
CREATE UNIQUE INDEX IF NOT EXISTS sites_alias ON p_hosting_local.sites (project_id, env, ref_key);
