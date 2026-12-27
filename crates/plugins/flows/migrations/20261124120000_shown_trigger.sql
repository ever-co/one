-- A run's trigger as people see it (spec 082 / H61): its fields
-- filtered with the workspace's secret values and those of the resources its steps' targets name,
-- as far as the fields and the inputs fill them, when the run is recorded. A value set again after
-- the run ended is no secret's any more, so a filter built later would show it: this copy never held
-- it. `trigger` keeps what the run's steps read, as it is. NULL on rows from before this column, and
-- when the values could not be read as the run was recorded: the trigger is then filtered as it is
-- shown, as before.
--
-- `shown_trigger_whole`: every step's target was filled when the copy was made. A target that only an
-- earlier step's outputs fill is not, so the copy may hold that resource's value: it is then shown only
-- through the run's filter as it stands, never alone.
ALTER TABLE p_flows.runs ADD COLUMN IF NOT EXISTS shown_trigger JSONB;
ALTER TABLE p_flows.runs ADD COLUMN IF NOT EXISTS shown_trigger_whole BOOLEAN NOT NULL DEFAULT false;
