-- When the build's start was first sent to its builder, written in its
-- own transaction just before the call. A start that runs again (a retry, or a process that died
-- before its step committed) in a process that holds no redactor for the build holds none, so
-- what the builder prints is hidden: the builder answers a start under the same key with the
-- build it took, which runs the job sent first, and a job composed again holds another push grant
-- and clone token.
ALTER TABLE p_builds.builds ADD COLUMN IF NOT EXISTS start_sent_at TIMESTAMPTZ;
