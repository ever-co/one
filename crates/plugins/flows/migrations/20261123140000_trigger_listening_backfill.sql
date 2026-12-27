-- spec 082 / H61. The trigger rows from before `listening_since` listen
-- since their workflow was created: its `created_at`, the time its first save's transaction
-- began, the time a new workflow's triggers get. No trigger listened before its workflow existed,
-- so this drops no event those rows would rightly take, and a save that keeps such a trigger keeps
-- that time. A row an older server writes during a rolling deploy is still NULL: it takes every
-- event, as before the column, and a save that keeps it keeps it NULL.
UPDATE p_flows.triggers t SET listening_since = w.created_at
  FROM p_flows.workflows w
 WHERE w.id = t.workflow_id AND t.listening_since IS NULL;
-- When the workflow was last resumed: the time the resume's transaction began, which its triggers'
-- `listening_since` then holds. An event committed before it, taken after it, that a trigger
-- matches is recorded `skipped` (`workflow_resumed`), never run.
ALTER TABLE p_flows.workflows ADD COLUMN IF NOT EXISTS resumed_at TIMESTAMPTZ;
