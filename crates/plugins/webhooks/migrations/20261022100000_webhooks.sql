-- Outgoing webhooks (D6): endpoints per team, one message per event, one delivery per endpoint.
CREATE TABLE IF NOT EXISTS p_webhooks.endpoints (
    id              TEXT        PRIMARY KEY,
    workspace_id    TEXT        NOT NULL,
    url             TEXT        NOT NULL,
    description     TEXT        NOT NULL DEFAULT '',
    -- empty = every catalogue event
    event_types     TEXT[]      NOT NULL DEFAULT '{}',
    -- the whsec_ secret, sealed with ONE_SEAL_KEYS (AAD webhooks:<id>)
    secret_sealed   TEXT        NOT NULL,
    enabled         BOOLEAN     NOT NULL DEFAULT true,
    disabled_reason TEXT,
    failing_since   TIMESTAMPTZ,
    created_by      TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS endpoints_workspace ON p_webhooks.endpoints (workspace_id);

CREATE TABLE IF NOT EXISTS p_webhooks.messages (
    id           TEXT        PRIMARY KEY,
    workspace_id TEXT        NOT NULL,
    -- the outbox event (or test) it came from: replays never duplicate a message
    source_id    TEXT        NOT NULL UNIQUE,
    event_type   TEXT        NOT NULL,
    payload      JSONB       NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS p_webhooks.deliveries (
    id              TEXT        PRIMARY KEY,
    endpoint_id     TEXT        NOT NULL REFERENCES p_webhooks.endpoints(id) ON DELETE CASCADE,
    message_id      TEXT        NOT NULL REFERENCES p_webhooks.messages(id) ON DELETE CASCADE,
    workspace_id    TEXT        NOT NULL,
    -- pending | succeeded | failed
    status          TEXT        NOT NULL DEFAULT 'pending',
    attempts        INTEGER     NOT NULL DEFAULT 0,
    last_status     INTEGER,
    last_response   TEXT,
    last_error      TEXT,
    last_attempt_at TIMESTAMPTZ,
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS deliveries_due ON p_webhooks.deliveries (next_attempt_at) WHERE status = 'pending';
CREATE INDEX IF NOT EXISTS deliveries_endpoint ON p_webhooks.deliveries (endpoint_id, created_at DESC);
