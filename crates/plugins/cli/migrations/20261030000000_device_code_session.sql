-- The session that approved a device code (spec 011 D9): a code approved under a team's own SSO
-- mints a key only while that sign-in still holds. `team_sso`: approved from a team's SSO session
-- (T-b): the key it mints never starts work with the person's own Git token.
ALTER TABLE p_cli.device_codes ADD COLUMN IF NOT EXISTS approved_session_id TEXT;
ALTER TABLE p_cli.device_codes ADD COLUMN IF NOT EXISTS team_sso BOOLEAN NOT NULL DEFAULT false;
