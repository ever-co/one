-- Who saved the trigger that made a hook (spec 082 / H61): only they are shown its
-- secret, not anyone else who may write workflows. A hook made before this column falls back to the
-- workflow's last saver.
ALTER TABLE p_flows.hooks ADD COLUMN IF NOT EXISTS created_by TEXT;
