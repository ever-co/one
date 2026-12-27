-- Renders built for Ever-hosted sites, which render each project environment serves (with the
-- site's own tokens), and the custom domains attached to each project.
CREATE TABLE IF NOT EXISTS p_hosting.renders (
    render_id     TEXT        PRIMARY KEY,
    project_id    TEXT        NOT NULL,
    env           TEXT        NOT NULL,
    artifact_key  TEXT        NOT NULL,
    deployment_id TEXT,
    env_names     JSONB       NOT NULL DEFAULT '{}',
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS p_hosting.sites (
    project_id       TEXT        NOT NULL,
    env              TEXT        NOT NULL,
    workspace_id     TEXT        NOT NULL,
    render_id        TEXT        NOT NULL REFERENCES p_hosting.renders(render_id),
    revalidate_token TEXT        NOT NULL,
    ui_token         TEXT        NOT NULL,
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (project_id, env)
);
CREATE TABLE IF NOT EXISTS p_hosting.domains (
    project_id TEXT NOT NULL,
    name       TEXT NOT NULL,
    PRIMARY KEY (project_id, name)
);
