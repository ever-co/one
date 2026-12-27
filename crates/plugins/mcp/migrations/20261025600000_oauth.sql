-- OAuth 2.1 for remote MCP clients (spec 006 decision 9). Codes and refresh tokens are stored as
-- hashes only; access tokens are ordinary API keys (one_api_keys).
CREATE TABLE IF NOT EXISTS p_mcp.clients (
    id            TEXT        PRIMARY KEY,
    name          TEXT        NOT NULL,
    redirect_uris TEXT[]      NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS p_mcp.codes (
    code_hash    TEXT        PRIMARY KEY,
    client_id    TEXT        NOT NULL REFERENCES p_mcp.clients(id) ON DELETE CASCADE,
    account_id   TEXT        NOT NULL REFERENCES one_accounts(id) ON DELETE CASCADE,
    workspace_id TEXT        NOT NULL REFERENCES one_workspaces(id) ON DELETE CASCADE,
    redirect_uri TEXT        NOT NULL,
    challenge    TEXT        NOT NULL,
    scopes       TEXT[]      NOT NULL DEFAULT '{}',
    resource     TEXT,
    expires_at   TIMESTAMPTZ NOT NULL
);
CREATE TABLE IF NOT EXISTS p_mcp.grants (
    id                    TEXT        PRIMARY KEY,
    client_id             TEXT        NOT NULL REFERENCES p_mcp.clients(id) ON DELETE CASCADE,
    account_id            TEXT        NOT NULL REFERENCES one_accounts(id) ON DELETE CASCADE,
    workspace_id          TEXT        NOT NULL REFERENCES one_workspaces(id) ON DELETE CASCADE,
    scopes                TEXT[]      NOT NULL DEFAULT '{}',
    refresh_hash          TEXT        NOT NULL UNIQUE,
    previous_refresh_hash TEXT,
    access_key_id         TEXT,
    created_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    refreshed_at          TIMESTAMPTZ,
    expires_at            TIMESTAMPTZ NOT NULL,
    revoked_at            TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS grants_previous ON p_mcp.grants (previous_refresh_hash);
