-- Spec 040 / H19: a job's row mirrors its definition in its resource's current
-- release (`jobs.sync`), and what its target reports of each attempt becomes a run row. The
-- command is the job's as defined (a script lowered to its interpreter), never a variable's value.

ALTER TABLE p_jobs.jobs ADD COLUMN IF NOT EXISTS project_id TEXT;
ALTER TABLE p_jobs.jobs ADD COLUMN IF NOT EXISTS environment_id TEXT;
ALTER TABLE p_jobs.jobs ADD COLUMN IF NOT EXISTS process TEXT;
ALTER TABLE p_jobs.jobs ADD COLUMN IF NOT EXISTS command JSONB NOT NULL DEFAULT '[]'::jsonb;
ALTER TABLE p_jobs.jobs ADD COLUMN IF NOT EXISTS starting_deadline_s INT NOT NULL DEFAULT 300;
ALTER TABLE p_jobs.jobs ADD COLUMN IF NOT EXISTS active_deadline_s INT NOT NULL DEFAULT 3600;

CREATE INDEX IF NOT EXISTS jobs_workspace_resource
    ON p_jobs.jobs (workspace_id, resource_id) WHERE deleted_at IS NULL;
