-- Whether a run ended while a step's work may still run (spec 082 / H61):
-- a kind that could not look up work whose start was lost, a cancel refused for good, a timed-out
-- kind that could not be stopped, an attempt left open when the program ended. Shown on the run
-- and on its ended event.
ALTER TABLE p_flows.runs ADD COLUMN IF NOT EXISTS work_may_run BOOLEAN NOT NULL DEFAULT false;
