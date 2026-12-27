-- Contact requests: stored before any mail is attempted.
CREATE TABLE IF NOT EXISTS p_contact.leads (
    id           TEXT        PRIMARY KEY,
    reason       TEXT        NOT NULL DEFAULT 'Enterprise',
    first_name   TEXT        NOT NULL,
    last_name    TEXT        NOT NULL,
    email        TEXT        NOT NULL,
    company      TEXT        NOT NULL,
    employees    BIGINT      NOT NULL DEFAULT 0,
    servers      BIGINT      NOT NULL DEFAULT 0,
    kubernetes   BOOLEAN     NOT NULL DEFAULT false,
    message      TEXT        NOT NULL,
    account_id   TEXT        NOT NULL,
    workspace_id TEXT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS leads_account ON p_contact.leads (account_id, created_at);
CREATE INDEX IF NOT EXISTS leads_created ON p_contact.leads (created_at DESC);
