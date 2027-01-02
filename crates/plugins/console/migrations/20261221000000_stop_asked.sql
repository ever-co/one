-- The stop of an ended session's job, owed until its runner answers. Set with the end, before the
-- runner is asked; then the last time it was asked without an answer. The reaper asks again each
-- pass, the longest waiting first. NULL when no stop is owed. Asking again for a job that did stop
-- is harmless: a runner's `end` is idempotent.
ALTER TABLE p_console.sessions ADD COLUMN IF NOT EXISTS stop_asked_at TIMESTAMPTZ;
CREATE INDEX IF NOT EXISTS sessions_stop_owed ON p_console.sessions (stop_asked_at)
    WHERE stop_asked_at IS NOT NULL;
