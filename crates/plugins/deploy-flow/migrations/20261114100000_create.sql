-- One-flow Git deploy, create (spec 083 / H62): which run of the create program a flow is on
-- (1 for the first create, one more per retry). Request keys of the operations a run makes are
-- `<flow>:<run>:<seq>`, so a retry after compensation makes new objects. Expand only.
ALTER TABLE p_deploy_flow.flows ADD COLUMN IF NOT EXISTS run INTEGER NOT NULL DEFAULT 0;
