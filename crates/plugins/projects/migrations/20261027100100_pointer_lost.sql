-- The pointer check (R42).
-- pointer_lost_at: when it marked the project dangling. Only such a project is brought back by
--   it; one dangling for another reason (its registry entry removed) stays so.
-- pointer_misses: checks in a row that found the repository gone. Two are needed before the
--   project is marked dangling, and a miss is re-checked after 30 minutes, not six hours.
ALTER TABLE p_projects.projects ADD COLUMN IF NOT EXISTS pointer_lost_at TIMESTAMPTZ;
ALTER TABLE p_projects.projects ADD COLUMN IF NOT EXISTS pointer_misses INT NOT NULL DEFAULT 0;
CREATE INDEX IF NOT EXISTS projects_pointer_due
    ON p_projects.projects (pointer_checked_at NULLS FIRST, created_at)
    WHERE status IN ('active', 'dangling');
