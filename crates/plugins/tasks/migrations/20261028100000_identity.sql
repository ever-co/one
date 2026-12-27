-- The identity a task's program asks for (R109, spec 009): a per-task token, hashed, that
-- the program (not the runner agent) holds as EVER_AUTH_TOKEN. Only tasks with an actor get one.
ALTER TABLE p_tasks.tasks ADD COLUMN IF NOT EXISTS identity_hash TEXT;
CREATE INDEX IF NOT EXISTS tasks_identity ON p_tasks.tasks (identity_hash)
    WHERE identity_hash IS NOT NULL;
