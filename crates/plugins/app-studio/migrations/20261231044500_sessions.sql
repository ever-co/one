-- Private template handoff. No generated code, prompts, model traffic or
-- repository credentials are stored with a selection.
CREATE TABLE IF NOT EXISTS p_app_studio.sessions (
    id TEXT PRIMARY KEY CHECK (id ~ '^crs_[0-9A-HJKMNP-TV-Z]{26}$'),
    workspace_id TEXT NOT NULL,
    author_id TEXT NOT NULL,
    request_key TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind = 'template'),
    template_id TEXT NOT NULL,
    source JSONB NOT NULL CHECK (jsonb_typeof(source)='object'),
    limits JSONB NOT NULL DEFAULT '{"usd":0,"minutes":0,"rounds":0,"real_models_usd":0}',
    spent_usd NUMERIC(12,6) NOT NULL DEFAULT 0 CHECK (spent_usd = 0),
    status TEXT NOT NULL CHECK (status IN ('waiting','canceled','expired')),
    step TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp(),
    expires_at TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp() + INTERVAL '30 days',
    UNIQUE(workspace_id, author_id, request_key)
);
CREATE INDEX IF NOT EXISTS sessions_by_workspace ON p_app_studio.sessions(workspace_id, id DESC);
CREATE INDEX IF NOT EXISTS waiting_by_expiry ON p_app_studio.sessions(workspace_id, expires_at, author_id)
    WHERE status='waiting';
