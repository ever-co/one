-- Spec 040 / H19: what `jobs.watch` and `jobs.prune` need of a job's row, mirrored
-- from its release by `jobs.sync`: the target its resource is placed on (whose health tells a
-- missed occurrence from one not heard of yet), how many runs and days of history it keeps, and
-- whether a succeeded run is announced. `watched_until` is how far the watch has looked.

ALTER TABLE p_jobs.jobs ADD COLUMN IF NOT EXISTS target_id TEXT;
ALTER TABLE p_jobs.jobs ADD COLUMN IF NOT EXISTS keep_runs INT NOT NULL DEFAULT 100;
ALTER TABLE p_jobs.jobs ADD COLUMN IF NOT EXISTS keep_days INT NOT NULL DEFAULT 30;
ALTER TABLE p_jobs.jobs ADD COLUMN IF NOT EXISTS notify_on_success BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE p_jobs.jobs ADD COLUMN IF NOT EXISTS watched_until TIMESTAMPTZ;

-- The watch pages through the scheduled jobs in id order.
CREATE INDEX IF NOT EXISTS jobs_watched
    ON p_jobs.jobs (id) WHERE deleted_at IS NULL AND schedule IS NOT NULL AND NOT suspended;
-- Retention ranks each job's runs, and the runs no job holds by resource, newest first.
CREATE INDEX IF NOT EXISTS runs_job_created ON p_jobs.runs (job_id, created_at DESC, id DESC);
