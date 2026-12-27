-- The last plugin census of each project (from `0 plugin list --json` on a runner) and the last
-- write's outcome. Ever One keeps no catalogue of its own (R103).
CREATE TABLE IF NOT EXISTS p_integrations.snapshots (
    project_id   TEXT        PRIMARY KEY,
    workspace_id TEXT        NOT NULL,
    -- refreshing | ready | failed
    state        TEXT        NOT NULL DEFAULT 'refreshing',
    plugins      JSONB,
    last_result  JSONB,
    error        TEXT,
    task_id      TEXT,
    refreshed_at TIMESTAMPTZ,
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
