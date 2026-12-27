-- When the `admit` step let a build in (spec 032 decision 20): from then on the build counts against
-- its workspace's running builds, not only once a builder runs it, so two admits at the same time
-- cannot both take the last place.
ALTER TABLE p_builds.builds ADD COLUMN IF NOT EXISTS admitted_at TIMESTAMPTZ;
