-- Why the platform ended a session (R60's `ended` event: idle, max-duration, never-started,
-- never-ready, runner-lost, ended-by-member), so a page that loads later can still say why. NULL
-- when the program itself ended (its exit code says how).
ALTER TABLE p_console.sessions ADD COLUMN IF NOT EXISTS ended_detail TEXT;
