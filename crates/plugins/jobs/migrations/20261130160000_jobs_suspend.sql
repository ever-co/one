-- Spec 040 / H19: auto-suspension and the suspensions told to targets. A job's
-- `max_consecutive_failures` is mirrored from its release by `jobs.sync` (0: never suspended on
-- its own). `suspended_at` is when it was suspended. `pushed_suspended` is what its target was
-- last told: `jobs.push` tells the target again while the two differ.

ALTER TABLE p_jobs.jobs ADD COLUMN IF NOT EXISTS max_consecutive_failures INT NOT NULL DEFAULT 0;
ALTER TABLE p_jobs.jobs ADD COLUMN IF NOT EXISTS suspended_at TIMESTAMPTZ;
ALTER TABLE p_jobs.jobs ADD COLUMN IF NOT EXISTS pushed_suspended BOOLEAN NOT NULL DEFAULT false;

-- `jobs.push` finds the resources whose target was not told yet.
CREATE INDEX IF NOT EXISTS jobs_unpushed
    ON p_jobs.jobs (resource_id) WHERE deleted_at IS NULL AND suspended <> pushed_suspended;
