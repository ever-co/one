-- A console session's primitive state (R66): only the allowlist.
-- The active profile's NAME, checkpoint handles (Git refs in the person's repository) and
-- background worker ids. Never an overlay, a secret, a diff or any project content.
CREATE TABLE IF NOT EXISTS p_console.session_state (
    session_id      TEXT        PRIMARY KEY REFERENCES p_console.sessions(id) ON DELETE CASCADE,
    project_id      TEXT        NOT NULL,
    active_profile  TEXT,
    -- [{checkpointId, dataRepoRef, conversationRef}], newest last, at most 32.
    checkpoint_refs JSONB       NOT NULL DEFAULT '[]',
    worker_ids      TEXT[]      NOT NULL DEFAULT '{}',
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
