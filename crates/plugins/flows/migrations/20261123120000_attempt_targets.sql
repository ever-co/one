-- spec 082 / H61: each step attempt keeps the target it acted
-- on, filled in, when it begins (JSON `null`: none), so what a run shows can still be filtered
-- with its resources' secret values once its version no longer reads. A row kept before this
-- column existed has no value: its run's filter is withheld then, as before.
ALTER TABLE p_flows.run_steps ADD COLUMN IF NOT EXISTS target JSONB;
