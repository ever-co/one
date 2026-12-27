-- Metric exports (spec 037 / H16 decision 22): a workspace's minutes pushed to a
-- destination of its own every minute through a `MetricPushers` kind. `last_pushed_bucket` is the
-- newest minute the destination took; a minute is pushed again until it is taken, never after.
CREATE TABLE IF NOT EXISTS p_observe.exports (
    id                 TEXT PRIMARY KEY,
    workspace_id       TEXT NOT NULL,
    name               TEXT NOT NULL,
    kind               TEXT NOT NULL,
    config             JSONB NOT NULL,
    secret_sealed      TEXT,
    filters            JSONB NOT NULL DEFAULT '{}',
    last_pushed_bucket TIMESTAMPTZ,
    pushed             BIGINT NOT NULL DEFAULT 0,
    failing_since      TIMESTAMPTZ,
    last_error         TEXT,
    enabled            BOOLEAN NOT NULL DEFAULT true,
    created_by         TEXT,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, name)
);
