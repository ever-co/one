-- Run-to-completion work on a runner (Zero 055 rebake/task). Only the token's hash is kept; the
-- job's environment is never stored.
CREATE TABLE IF NOT EXISTS p_tasks.tasks (
    id           TEXT        PRIMARY KEY,
    workspace_id TEXT        NOT NULL,
    project_id   TEXT,
    purpose      TEXT        NOT NULL,
    command      TEXT        NOT NULL,
    runner       TEXT        NOT NULL,
    job_id       TEXT,
    token_hash   TEXT        NOT NULL,
    -- starting | running | done | failed
    state        TEXT        NOT NULL DEFAULT 'starting',
    exit_code    INTEGER,
    error        TEXT,
    output_tail  TEXT,
    result       JSONB,
    artifact_key TEXT,
    payload      JSONB       NOT NULL DEFAULT '{}',
    created_by   TEXT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    ended_at     TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS tasks_workspace ON p_tasks.tasks (workspace_id, created_at DESC);
CREATE INDEX IF NOT EXISTS tasks_open ON p_tasks.tasks (state, created_at) WHERE state IN ('starting', 'running');
