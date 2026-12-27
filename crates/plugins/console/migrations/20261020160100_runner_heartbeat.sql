-- When the runner last proved it is alive (its socket pings every 30 s). A running session whose
-- runner has been silent for minutes is gone (process restart, node lost) and is ended.
ALTER TABLE p_console.sessions ADD COLUMN IF NOT EXISTS runner_seen_at TIMESTAMPTZ;
