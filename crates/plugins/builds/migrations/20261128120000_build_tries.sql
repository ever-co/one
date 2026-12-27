-- How many tries of the build's start this version of One made,
-- each counted in its own transaction before it composes the job. A start counted first at a try
-- that follows tries not counted here (a version before this one made them, during the upgrade,
-- and may have sent a start it never counted) holds no redactor, so the build's text is hidden;
-- a try that failed while composing the job, or before its start was counted, is counted, so the
-- try after it holds its job's values.
ALTER TABLE p_builds.builds ADD COLUMN IF NOT EXISTS build_tries INTEGER NOT NULL DEFAULT 0;
