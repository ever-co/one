-- RFC 8628 device codes for `0 login`. Only the device code's hash is kept; the API key is issued
-- at the token exchange, so no raw key is ever stored here.
CREATE TABLE IF NOT EXISTS p_cli.device_codes (
    device_code_hash TEXT        PRIMARY KEY,
    user_code        TEXT        NOT NULL UNIQUE,
    client_id        TEXT        NOT NULL,
    scopes           TEXT[]      NOT NULL,
    -- pending | approved | denied | consumed
    status           TEXT        NOT NULL DEFAULT 'pending',
    interval_s       BIGINT      NOT NULL DEFAULT 5,
    account_id       TEXT,
    workspace_id     TEXT,
    api_key_id       TEXT,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at       TIMESTAMPTZ NOT NULL,
    last_polled_at   TIMESTAMPTZ,
    decided_at       TIMESTAMPTZ
);
