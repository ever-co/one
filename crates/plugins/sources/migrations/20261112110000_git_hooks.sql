-- Generic webhooks (spec 029 / H08 decision 21): `kind = git` rows of p_sources.hooks, one per
-- resource. The index makes "one" hold under two creates at once.
CREATE UNIQUE INDEX IF NOT EXISTS hooks_git_resource
    ON p_sources.hooks (resource_id) WHERE kind = 'git';
