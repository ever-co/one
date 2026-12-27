-- When a watch's repo stopped being visible to any current member (security walkthrough T9).
-- Kept apart from `status`: an installation's suspend/unsuspend never touches it, the watch stops
-- reading while it is set, and the six-hourly re-check clears it once a member can see the repo.
ALTER TABLE p_projects.watches ADD COLUMN IF NOT EXISTS access_lost_at TIMESTAMPTZ;
