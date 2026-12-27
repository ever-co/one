-- Pseudonymous product events: ids and scalar facts only, never identities (R91).
CREATE TABLE IF NOT EXISTS p_analytics.events (
    id           TEXT        PRIMARY KEY,
    name         TEXT        NOT NULL CHECK (name ~ '^[a-z0-9_.]{1,64}$'),
    account_id   TEXT,
    workspace_id TEXT,
    properties   JSONB       NOT NULL DEFAULT '{}',
    at           TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS events_at ON p_analytics.events (at);
CREATE INDEX IF NOT EXISTS events_name_at ON p_analytics.events (name, at);
