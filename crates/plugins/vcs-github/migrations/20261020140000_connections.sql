-- A person's GitHub connection: user-to-server tokens, SEALED (AES-256-GCM, row-bound AAD).
CREATE TABLE IF NOT EXISTS p_vcs_github.connections (
    account_id          TEXT        PRIMARY KEY REFERENCES one_accounts(id) ON DELETE CASCADE,
    github_user_id      TEXT        NOT NULL,
    login               TEXT        NOT NULL,
    avatar_url          TEXT,
    access_token        TEXT        NOT NULL,
    refresh_token       TEXT,
    expires_at          TIMESTAMPTZ,
    refresh_expires_at  TIMESTAMPTZ,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Webhook deliveries seen (X-GitHub-Delivery), so a redelivery is acknowledged without a second
-- event. Old rows can be pruned; GitHub redelivers for at most a few days.
CREATE TABLE IF NOT EXISTS p_vcs_github.deliveries (
    delivery_id  TEXT        PRIMARY KEY,
    event        TEXT        NOT NULL,
    received_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
