-- A workspace's lines over a time range, whatever their resource (spec 037 / H16 decision 25):
-- an alert's `log` rule counts a workspace's matches over its window every 30 s, and a
-- search across a workspace reads newest first. Created on every partition.
CREATE INDEX IF NOT EXISTS lines_workspace_ts ON p_logs.lines (workspace_id, ts DESC);
