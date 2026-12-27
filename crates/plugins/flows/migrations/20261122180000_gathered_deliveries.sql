-- spec 082 / H61: the delivery of a start a trigger asked for that
-- gathered into a like run (`runs.repeats`) is kept with that run, so the same delivery sent
-- again answers `duplicate`, as one that started or recorded a run of its own does
-- (`runs.dedupe_key`). It goes with its run.
CREATE TABLE IF NOT EXISTS p_flows.gathered_deliveries (
    workflow_id TEXT NOT NULL,
    dedupe_key  TEXT NOT NULL,
    run_id      TEXT NOT NULL REFERENCES p_flows.runs (id) ON DELETE CASCADE,
    PRIMARY KEY (workflow_id, dedupe_key)
);
CREATE INDEX IF NOT EXISTS gathered_deliveries_run ON p_flows.gathered_deliveries (run_id);
