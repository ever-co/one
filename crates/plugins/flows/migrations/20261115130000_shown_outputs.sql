-- A step attempt's outputs as people see them (spec 082 / H61):
-- filtered with the attempt's log filter when they are written, as its log lines are. The
-- run view shows these; `outputs` keeps what the step handed on, which a later step reads as it is.
ALTER TABLE p_flows.run_steps ADD COLUMN IF NOT EXISTS shown_outputs JSONB;
