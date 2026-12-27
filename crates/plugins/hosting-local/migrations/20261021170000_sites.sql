-- Immutable renders built by runner tasks, and which render each project environment serves.
CREATE TABLE IF NOT EXISTS p_hosting_local.renders (
    render_id     TEXT        PRIMARY KEY,
    project_id    TEXT        NOT NULL,
    env           TEXT        NOT NULL,
    artifact_key  TEXT        NOT NULL,
    deployment_id TEXT,
    -- VAR -> secret name, from the project's ever.yml at deploy time (R81)
    env_names     JSONB       NOT NULL DEFAULT '{}',
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS renders_project ON p_hosting_local.renders (project_id, created_at DESC);

CREATE TABLE IF NOT EXISTS p_hosting_local.sites (
    project_id   TEXT        NOT NULL,
    env          TEXT        NOT NULL,
    workspace_id TEXT        NOT NULL,
    host         TEXT        NOT NULL UNIQUE,
    render_id    TEXT        NOT NULL REFERENCES p_hosting_local.renders(render_id),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (project_id, env)
);
