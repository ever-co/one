-- A key approved from a team's own SSO session (spec 011 T-b): work it starts never gets the
-- person's own Git token.
ALTER TABLE one_api_keys ADD COLUMN IF NOT EXISTS team_sso BOOLEAN NOT NULL DEFAULT false;
