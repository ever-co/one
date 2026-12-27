-- Work started from a team's own SSO (spec 011 T-b): its program never receives the person's own
-- Git token (no token in the clone URL, none from `ever-auth`).
ALTER TABLE p_tasks.tasks ADD COLUMN IF NOT EXISTS scoped BOOLEAN NOT NULL DEFAULT false;
