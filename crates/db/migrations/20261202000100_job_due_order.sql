-- First due, first served, across every plugin's jobs (spec 038 / H17). Claiming untimed jobs before
-- every timed one (`run_at NULLS FIRST`) would let one plugin's backlog of untimed jobs hold back
-- every other plugin's due jobs, so a job queued with no time counts as due when it was made: the claim
-- takes the earliest `COALESCE(run_at, created_at)` among the unclaimed jobs through `one_job_due`, and a
-- job whose worker died (claimed over five minutes ago, never finished) through `one_job_claimed`; both
-- are index-backed. `one_job_claimable` serves only the untimed-first order, so it goes.
CREATE INDEX IF NOT EXISTS one_job_due
    ON one_job ((COALESCE(run_at, created_at)), id)
    WHERE claimed_at IS NULL AND completed_at IS NULL AND parked_at IS NULL;

CREATE INDEX IF NOT EXISTS one_job_claimed
    ON one_job (claimed_at)
    WHERE claimed_at IS NOT NULL AND completed_at IS NULL AND parked_at IS NULL;

DROP INDEX IF EXISTS one_job_claimable;
