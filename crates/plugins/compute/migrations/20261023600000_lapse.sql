-- When an end was first asked for (ends are re-sent until the agent reports), and when a team
-- lost the plan that allows its managed servers (they are removed seven days later).
ALTER TABLE p_compute.server_jobs ADD COLUMN IF NOT EXISTS end_requested_at TIMESTAMPTZ;
ALTER TABLE p_compute.servers ADD COLUMN IF NOT EXISTS lapsed_at TIMESTAMPTZ;
