-- spec 082 / H61: the trigger consumer's inbox, one per workspace. The consumer
-- records each event a workspace's triggers listen to here (one statement, no lock) and that
-- workspace's `flows.inbox` program takes them in order, so a burst in one workspace delays only
-- its own triggers. A row goes once its event is handled; a failure that may clear keeps it,
-- tried again at `next_at`.
CREATE TABLE IF NOT EXISTS p_flows.inbox (
    id           BIGSERIAL   PRIMARY KEY,
    workspace_id TEXT        NOT NULL,
    event_id     TEXT        NOT NULL,
    event_seq    BIGINT      NOT NULL,
    event_topic  TEXT        NOT NULL,
    event_type   TEXT        NOT NULL,
    event_at     TIMESTAMPTZ NOT NULL,
    event_data   JSONB       NOT NULL,
    tries        INT         NOT NULL DEFAULT 0,
    next_at      TIMESTAMPTZ,
    UNIQUE (workspace_id, event_id)
);
CREATE INDEX IF NOT EXISTS inbox_order ON p_flows.inbox (workspace_id, id);

-- The workspace whose inbox a `flows.inbox` program takes. `generation` grows with each event
-- recorded, so the program ends only when no event came after it last looked.
CREATE TABLE IF NOT EXISTS p_flows.inbox_drains (
    workspace_id TEXT   PRIMARY KEY,
    program_id   TEXT,
    generation   BIGINT NOT NULL DEFAULT 0
);

-- Q-H61-7: the repeats of a skipped or refused run (the same trigger, debounce key, status and
-- reason) within the trigger's debounce window, or a minute without one, gather into it.
ALTER TABLE p_flows.runs ADD COLUMN IF NOT EXISTS repeats INT NOT NULL DEFAULT 0;
ALTER TABLE p_flows.runs ADD COLUMN IF NOT EXISTS repeat_key TEXT;
CREATE INDEX IF NOT EXISTS runs_repeat ON p_flows.runs (workflow_id, repeat_key, finished_at)
    WHERE repeat_key IS NOT NULL;
