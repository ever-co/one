-- The conversation's latest message came from a team's own SSO session (spec 011 T-b): the
-- actions it runs never start work with the person's own Git token.
ALTER TABLE p_assistant.conversations ADD COLUMN IF NOT EXISTS team_sso BOOLEAN NOT NULL DEFAULT false;
