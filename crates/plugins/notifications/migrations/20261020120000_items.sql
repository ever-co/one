-- The in-app inbox. One row per (source event, recipient): re-processing an event is a no-op.
CREATE TABLE IF NOT EXISTS p_notifications.items (
    id            TEXT        PRIMARY KEY,
    event_id      TEXT        NOT NULL,
    account_id    TEXT        NOT NULL,
    workspace_id  TEXT,
    kind          TEXT        NOT NULL,
    title         TEXT        NOT NULL,
    body          TEXT,
    href          TEXT,
    read_at       TIMESTAMPTZ,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (event_id, account_id)
);
CREATE INDEX IF NOT EXISTS items_account ON p_notifications.items (account_id, id DESC);
CREATE INDEX IF NOT EXISTS items_unread ON p_notifications.items (account_id) WHERE read_at IS NULL;
