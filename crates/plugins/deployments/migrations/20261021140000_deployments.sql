-- Deployments (Zero 049): one row per shipped deploy. `id` (dpl_…) is never the render id.
CREATE TABLE IF NOT EXISTS p_deployments.deployments (
    id             TEXT        PRIMARY KEY,
    workspace_id   TEXT        NOT NULL,
    project_id     TEXT        NOT NULL,
    env            TEXT        NOT NULL,
    target         TEXT        NOT NULL,
    git_ref        TEXT,
    commit_sha     TEXT,
    render_id      TEXT,
    -- queued | building | ready | error | canceled | unknown (terminal ones are sticky)
    status         TEXT        NOT NULL DEFAULT 'queued',
    url            TEXT,
    pending_reason TEXT,
    -- console | cli | api
    source         TEXT        NOT NULL DEFAULT 'console',
    created_by     TEXT,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    ready_at       TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS deployments_workspace ON p_deployments.deployments (workspace_id, id DESC);
CREATE INDEX IF NOT EXISTS deployments_project ON p_deployments.deployments (project_id, env, created_at DESC);
CREATE UNIQUE INDEX IF NOT EXISTS deployments_one_per_render
    ON p_deployments.deployments (project_id, render_id) WHERE render_id IS NOT NULL;

-- What serves each environment of a project.
CREATE TABLE IF NOT EXISTS p_deployments.pointers (
    project_id    TEXT        NOT NULL,
    env           TEXT        NOT NULL,
    deployment_id TEXT        NOT NULL REFERENCES p_deployments.deployments(id) ON DELETE CASCADE,
    rolled_back   BOOLEAN     NOT NULL DEFAULT false,
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (project_id, env)
);
