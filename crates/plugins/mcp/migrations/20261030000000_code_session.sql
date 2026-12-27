-- The session that approved an authorization code (spec 011 D9): a code approved under a team's
-- own SSO is exchanged only while that sign-in still holds. `team_sso`: approved from a team's SSO
-- session (T-b): the grant's keys never start work with the person's own Git token.
ALTER TABLE p_mcp.codes ADD COLUMN IF NOT EXISTS session_id TEXT;
ALTER TABLE p_mcp.codes ADD COLUMN IF NOT EXISTS team_sso BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE p_mcp.grants ADD COLUMN IF NOT EXISTS team_sso BOOLEAN NOT NULL DEFAULT false;
