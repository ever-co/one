-- Per-ref previews (D17, R151), step 1 of 2 (expand): every alias of a site gets a ref key. ''
-- is the environment itself, so every existing row keeps its meaning. The 3-column indexes become
-- the primary keys in step 2, once every replica writes against them.
ALTER TABLE p_hosting.hosts   ADD COLUMN IF NOT EXISTS ref_key TEXT NOT NULL DEFAULT '';
ALTER TABLE p_hosting.sites   ADD COLUMN IF NOT EXISTS ref_key TEXT NOT NULL DEFAULT '';
ALTER TABLE p_hosting.renders ADD COLUMN IF NOT EXISTS ref_key TEXT NOT NULL DEFAULT '';
ALTER TABLE p_hosting.sites   ADD COLUMN IF NOT EXISTS last_deployed_at TIMESTAMPTZ NOT NULL DEFAULT now();
CREATE UNIQUE INDEX IF NOT EXISTS hosts_alias ON p_hosting.hosts (project_id, env, ref_key);
CREATE UNIQUE INDEX IF NOT EXISTS sites_alias ON p_hosting.sites (project_id, env, ref_key);
