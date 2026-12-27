-- Spec 011 (R24, workspace SSO).
-- A session a team's own identity provider created acts in that team only (I4).
ALTER TABLE one_sessions ADD COLUMN IF NOT EXISTS scope_workspace_id TEXT;
CREATE INDEX IF NOT EXISTS one_sessions_method ON one_sessions (auth_method) WHERE revoked_at IS NULL;

-- Extra sign-in methods an account-wide session has proved since it began (I5): each admits only
-- the team whose method it names, until it expires.
CREATE TABLE IF NOT EXISTS one_session_proofs (
    session_id TEXT        NOT NULL REFERENCES one_sessions(id) ON DELETE CASCADE,
    method     TEXT        NOT NULL,          -- `sso:<config_id>` or a login provider id
    proven_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (session_id, method)
);
CREATE INDEX IF NOT EXISTS one_session_proofs_method ON one_session_proofs (method);

-- The sign-in method the issuing principal satisfied in the key's workspace (I6).
ALTER TABLE one_api_keys ADD COLUMN IF NOT EXISTS auth_method TEXT;
CREATE INDEX IF NOT EXISTS one_api_keys_method ON one_api_keys (auth_method) WHERE revoked_at IS NULL;
