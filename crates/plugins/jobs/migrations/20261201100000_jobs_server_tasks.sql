-- Spec 040 / H19 decision 26: a server's built-in tasks are jobs of the server
-- (scope 'server-task'), which One fires itself each minute when their next occurrence has come.
CREATE INDEX IF NOT EXISTS jobs_server_tasks_due
    ON p_jobs.jobs (next_occurrence)
    WHERE scope = 'server-task' AND deleted_at IS NULL AND NOT suspended;
