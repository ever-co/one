-- spec 082 / H61: a trigger takes only the events
-- committed once it listened. `listening_since` is when it began to: the save that made it, or
-- changed its kind or its filter (a save that keeps both keeps its time), and its workflow's
-- latest resume. An event committed before (its time is its outbox row's `created_at`), brought
-- late by a consumer whose cursor is still behind it or delivered again, starts nothing of it.
-- NULL on the rows from before this column: they take every event, as before, until their
-- workflow is saved again or resumed.
ALTER TABLE p_flows.triggers ADD COLUMN IF NOT EXISTS listening_since TIMESTAMPTZ;
