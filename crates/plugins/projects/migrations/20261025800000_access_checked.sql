-- When a watch's repo was last confirmed visible to a current member of its team (security
-- walkthrough T9): an App-installation watch must not outlive the access that created it.
ALTER TABLE p_projects.watches ADD COLUMN IF NOT EXISTS access_checked_at TIMESTAMPTZ;
