-- The identity a session's `0` asks for (R21, R109): a per-session token, hashed, that the
-- program (not the runner agent) holds as EVER_AUTH_TOKEN.
ALTER TABLE p_console.sessions ADD COLUMN IF NOT EXISTS identity_hash TEXT;
CREATE INDEX IF NOT EXISTS sessions_identity ON p_console.sessions (identity_hash)
    WHERE identity_hash IS NOT NULL;
