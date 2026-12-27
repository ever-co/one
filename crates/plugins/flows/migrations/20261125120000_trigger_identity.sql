-- spec 082 / H61: an event
-- a trigger ran, delivered again once a save moved that trigger to another place among its
-- workflow's triggers, would run again if its delivery and its run's key were remembered by place.
-- A trigger is remembered by what it is: `trigger_key`, its kind and its filter as stored (two
-- filters that differ only in key order or spacing are one key), with its place among its
-- workflow's triggers of the same key (`n`, counted where it is read, from 0). A save keeps a
-- trigger's listening time by that identity, and its deliveries and its runs' keys are
-- remembered by it, so a move keeps all three. Generated, so a row an older server writes during a
-- rolling deploy has it too.
--
-- The applied migrations `20261123130000` and `20261123140000` keep their text:
-- where they say a NULL `listening_since` takes every event, it no longer does.
-- Such a row, which an older server writes during a rolling deploy, listens since
-- its workflow was created.
SET LOCAL lock_timeout = '5s';

ALTER TABLE p_flows.triggers
    ADD COLUMN IF NOT EXISTS trigger_key TEXT
    GENERATED ALWAYS AS (md5(kind || ' ' || filter::text)) STORED;

-- What the trigger consumer did with each event, per trigger identity. `p_flows.deliveries`
-- (by place) is no longer written; its rows age out as before.
CREATE TABLE IF NOT EXISTS p_flows.trigger_deliveries (
    workflow_id TEXT        NOT NULL REFERENCES p_flows.workflows (id),
    trigger_key TEXT        NOT NULL,
    trigger_n   INT         NOT NULL,
    event_id    TEXT        NOT NULL,
    at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workflow_id, trigger_key, trigger_n, event_id)
);
CREATE INDEX IF NOT EXISTS trigger_deliveries_at ON p_flows.trigger_deliveries (at);

-- The deliveries remembered by place, under the identity of the trigger at that place now, so an
-- event delivered again just after the deploy starts nothing a second time.
INSERT INTO p_flows.trigger_deliveries (workflow_id, trigger_key, trigger_n, event_id, at)
SELECT d.workflow_id, t.trigger_key, t.n, d.event_id, d.at
  FROM p_flows.deliveries d
  JOIN (SELECT workflow_id, idx, trigger_key,
               (row_number() OVER (PARTITION BY workflow_id, trigger_key ORDER BY idx) - 1)::int AS n
          FROM p_flows.triggers) t
    ON t.workflow_id = d.workflow_id AND t.idx = d.trigger_idx
ON CONFLICT DO NOTHING;
