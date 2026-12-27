-- Execution-backend choices per team (scope '_team') and per project (scope = project id).
-- A project's sandbox is also written Git-first to its data repo's ever.yml.
CREATE TABLE IF NOT EXISTS p_compute.selections (
    workspace_id TEXT        NOT NULL,
    scope        TEXT        NOT NULL,
    runner       TEXT,
    sandbox      TEXT,
    updated_by   TEXT,
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, scope)
);
