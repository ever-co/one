-- spec 082 / H61: what the trigger consumer did with each event, per trigger, so an event
-- delivered again changes nothing whatever its bucket became since; and what a bucket's events are
-- about, for its hold when it fires.
CREATE TABLE IF NOT EXISTS p_flows.deliveries (
    workflow_id TEXT        NOT NULL REFERENCES p_flows.workflows (id),
    trigger_idx INT         NOT NULL,
    event_id    TEXT        NOT NULL,
    at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workflow_id, trigger_idx, event_id)
);
CREATE INDEX IF NOT EXISTS deliveries_at ON p_flows.deliveries (at);

ALTER TABLE p_flows.buckets ADD COLUMN IF NOT EXISTS subject JSONB;
