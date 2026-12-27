-- How a request was served below its normal path (Zero 050 FR-028, R78): a JSON list of
-- `{ kind, detail? }`, NULL when clean (never an empty list, so the `degraded` filter and the
-- read path cannot disagree). A `detail` is free text from the runtime, so it is kept only where
-- `message` would be (R79); otherwise only the kinds are.
ALTER TABLE p_logs.records ADD COLUMN IF NOT EXISTS degradation JSONB;
-- `NOT VALID`: every existing row is NULL, so skipping the scan (and its exclusive lock on two
-- weeks of logs while ingest waits) leaves nothing unchecked; new writes are checked as usual.
ALTER TABLE p_logs.records
    ADD CONSTRAINT records_degradation_listed
    CHECK (degradation IS NULL
           OR (jsonb_typeof(degradation) = 'array' AND degradation <> '[]'::jsonb))
    NOT VALID;
-- The `degraded` filter: degraded records are few, so they get their own small index.
CREATE INDEX IF NOT EXISTS records_degraded_ts ON p_logs.records (workspace_id, ts DESC, id DESC)
    WHERE degradation IS NOT NULL;
