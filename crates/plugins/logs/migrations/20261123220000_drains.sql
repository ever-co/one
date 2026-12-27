-- Log drains (spec 037 / H16 decision 11): a workspace's hosting lines sent to a destination of
-- its own. `config` is the kind's own; `filters` keeps lines by project, environment, resource,
-- source and minimum level; `labels` names what each record carries. A `durable` drain reads
-- `lines` after its cursor (`cursor_ts`, `cursor_id`); a `best_effort` one is fed from ingest.
-- A drain that has failed for 24 h is paused (`paused_at`) until someone resumes it.
CREATE TABLE IF NOT EXISTS p_logs.drains (
    id            TEXT        PRIMARY KEY,
    workspace_id  TEXT        NOT NULL,
    name          TEXT        NOT NULL,
    kind          TEXT        NOT NULL,
    config        JSONB       NOT NULL,
    filters       JSONB       NOT NULL DEFAULT '{}',
    labels        TEXT[]      NOT NULL DEFAULT '{}',
    mode          TEXT        NOT NULL CHECK (mode IN ('durable', 'best_effort')),
    cursor_ts     TIMESTAMPTZ NOT NULL DEFAULT now(),
    cursor_id     TEXT        NOT NULL DEFAULT '',
    delivered     BIGINT      NOT NULL DEFAULT 0,
    dropped       BIGINT      NOT NULL DEFAULT 0,
    failing_since TIMESTAMPTZ,
    last_error    TEXT,
    paused_at     TIMESTAMPTZ,
    created_by    TEXT,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, name)
);
