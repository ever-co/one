-- The names a route answers on a node (spec 027 / H06 decisions 6, 12 and 15).

-- Each route's generated host (decision 12), allocated on first ask and kept: unique per
-- installation, one per workload (`<environment>/<resource>[@instance]`): its routes share it.
CREATE TABLE IF NOT EXISTS p_domains.generated_hosts (
    host           TEXT        PRIMARY KEY,
    owner          TEXT        NOT NULL UNIQUE,
    workspace_id   TEXT        NOT NULL,
    environment_id TEXT        NOT NULL,
    resource_id    TEXT        NOT NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS generated_hosts_resource ON p_domains.generated_hosts (resource_id);

-- A verified domain bound to one resource route (decision 15). One `(host, path)` answers one
-- route in the whole installation (decision 6): the unique index is the global conflict check.
CREATE TABLE IF NOT EXISTS p_domains.bindings (
    id             TEXT        PRIMARY KEY,
    domain_id      TEXT        NOT NULL REFERENCES p_domains.domains(id) ON DELETE CASCADE,
    workspace_id   TEXT        NOT NULL,
    host           TEXT        NOT NULL,
    path           TEXT        NOT NULL DEFAULT '/',
    environment_id TEXT        NOT NULL,
    resource_id    TEXT        NOT NULL,
    route          TEXT        NOT NULL,
    created_by     TEXT,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS bindings_host_path ON p_domains.bindings (host, path);
CREATE INDEX IF NOT EXISTS bindings_route
    ON p_domains.bindings (resource_id, environment_id, route);
