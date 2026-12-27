-- Spec 022 / H01 decision 16: a Zero deployment records the release of its render (a `zero-site`
-- release in p_resources, by id; plugins never join each other's tables). Nullable: rows from
-- before the resource model have none. Expand only.
ALTER TABLE p_deployments.deployments ADD COLUMN IF NOT EXISTS release_id TEXT;
