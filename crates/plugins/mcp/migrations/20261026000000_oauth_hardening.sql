-- Every refresh token a grant has spent: presenting any of them again ends the grant (a copy was
-- kept somewhere), not only the one before the current.
CREATE TABLE IF NOT EXISTS p_mcp.spent (
    refresh_hash TEXT        PRIMARY KEY,
    grant_id     TEXT        NOT NULL REFERENCES p_mcp.grants(id) ON DELETE CASCADE,
    at           TIMESTAMPTZ NOT NULL DEFAULT now()
);
-- A code is marked used rather than deleted, and names the grant it issued: replaying it revokes
-- that grant (OAuth 2.1 §4.1.3).
ALTER TABLE p_mcp.codes ADD COLUMN IF NOT EXISTS used_at TIMESTAMPTZ;
ALTER TABLE p_mcp.codes ADD COLUMN IF NOT EXISTS grant_id TEXT;
CREATE INDEX IF NOT EXISTS codes_expires ON p_mcp.codes (expires_at);
CREATE INDEX IF NOT EXISTS clients_created ON p_mcp.clients (created_at);
CREATE INDEX IF NOT EXISTS grants_key ON p_mcp.grants (access_key_id);
