-- How many starts of the build's job were sent to its builder,
-- counted in their own transaction just before each call. Each start composes the job anew
-- (another push grant, another clone token), and the builder runs whichever start it took, so a
-- process redacts the build's text only when it holds the job of every start counted; elsewhere
-- the text is hidden. `start_sent_at` (20261128100000) keeps when the first was sent.
ALTER TABLE p_builds.builds ADD COLUMN IF NOT EXISTS start_sends INTEGER NOT NULL DEFAULT 0;
