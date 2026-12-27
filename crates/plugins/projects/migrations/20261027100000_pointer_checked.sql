-- When each project's pointer was last checked (R42). Every six hours the reconciler asks the
-- team's members whether the repository is still there, and marks the project dangling, or
-- active again when it has come back.
ALTER TABLE p_projects.projects ADD COLUMN IF NOT EXISTS pointer_checked_at TIMESTAMPTZ;
