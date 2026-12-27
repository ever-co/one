-- Hosted console sessions: bookkeeping only (no content, no tokens — only the runner token's hash).
CREATE TABLE IF NOT EXISTS p_console.sessions (
    id                TEXT        PRIMARY KEY,
    workspace_id      TEXT        NOT NULL REFERENCES one_workspaces(id) ON DELETE CASCADE,
    project_id        TEXT        NOT NULL,
    project_slug      TEXT        NOT NULL,
    created_by        TEXT        REFERENCES one_accounts(id) ON DELETE SET NULL,
    -- local | docker | k8s | triggerdev
    runner            TEXT        NOT NULL,
    job_id            TEXT,
    -- starting | running | ended
    state             TEXT        NOT NULL DEFAULT 'starting',
    -- completed | crashed | closed
    ended_reason      TEXT,
    token_hash        TEXT        NOT NULL,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_at        TIMESTAMPTZ,
    ended_at          TIMESTAMPTZ,
    last_activity_at  TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS sessions_workspace ON p_console.sessions (workspace_id, created_at DESC);
CREATE INDEX IF NOT EXISTS sessions_live ON p_console.sessions (state) WHERE state <> 'ended';
