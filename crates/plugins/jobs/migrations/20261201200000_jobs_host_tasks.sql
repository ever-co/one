-- Spec 040 / H19 decision 27: a host task is a job of its server (scope 'host-task'),
-- which One fires itself each minute, as a server's built-in tasks.
CREATE INDEX IF NOT EXISTS jobs_host_tasks_due
    ON p_jobs.jobs (next_occurrence)
    WHERE scope = 'host-task' AND deleted_at IS NULL AND NOT suspended;
