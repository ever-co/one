-- A run's inputs as people see them (spec 082 / H61).
-- A child run's inputs are filled from its parent's outputs, which may hold a secret value: they
-- are kept here filtered with the parent's run filter, and every surface shows this column. A run
-- started by hand, by a trigger or as a replay keeps its inputs as they were given (a replay, the
-- original's shown copy). `inputs` keeps what the run's steps read, as it is. NULL on rows from
-- before this column: a child run's inputs are then not shown.
ALTER TABLE p_flows.runs ADD COLUMN IF NOT EXISTS shown_inputs JSONB;
