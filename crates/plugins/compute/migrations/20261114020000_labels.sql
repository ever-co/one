-- Labels, roles and server groups (spec 025 / H04 decision 18).
--
-- servers.labels         the labels a person set (`key=value`, Kubernetes node-label syntax);
--                        Ever One's `ever.*` labels are computed, never stored here.
-- servers.roles          `run` (default) and/or `build`.
-- p_compute.server_groups a workspace's saved label selectors (`tier=prod,zone!=a`), used by
--                        placement's `group` constraint and by pools.
ALTER TABLE p_compute.servers
    ADD COLUMN labels JSONB  NOT NULL DEFAULT '{}'::jsonb,
    ADD COLUMN roles  TEXT[] NOT NULL DEFAULT '{run}';

CREATE TABLE p_compute.server_groups (
    id            TEXT        PRIMARY KEY,
    workspace_id  TEXT        NOT NULL,
    name          TEXT        NOT NULL,
    selector      TEXT        NOT NULL,
    created_by    TEXT,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, name)
);
