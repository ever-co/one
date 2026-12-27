-- How many of a run's steps closed while their work was still winding down and is being watched
-- (spec 082 / H61): a `flows.watch` program per step asks
-- the step's kind until its work has stopped. The run says its work may still run while any watch
-- is open, or for good when `work_may_run` is set.
ALTER TABLE p_flows.runs ADD COLUMN IF NOT EXISTS work_watched INTEGER NOT NULL DEFAULT 0;
