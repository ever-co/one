-- A team's defaults (R45): tokens only. Git (the registry's ever.yml `defaults`) is
-- canonical; this mirrors it. Precedence everywhere: project -> workspace -> built-in.
CREATE TABLE IF NOT EXISTS p_projects.workspace_defaults (
    workspace_id  TEXT        PRIMARY KEY REFERENCES one_workspaces(id) ON DELETE CASCADE,
    renderer      TEXT,
    deploy_target TEXT,
    visibility    TEXT        CHECK (visibility IN ('public', 'private')),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
