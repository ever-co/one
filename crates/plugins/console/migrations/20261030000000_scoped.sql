-- A session started from a team's own SSO (spec 011 T-b): its program never receives the person's
-- own Git token (no token in the clone URL, none from the identity routes).
ALTER TABLE p_console.sessions ADD COLUMN IF NOT EXISTS scoped BOOLEAN NOT NULL DEFAULT false;
