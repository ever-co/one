-- Metrics in PostgreSQL (spec 037 / H16 decision 17, the `pg` store): one row per series
-- (a workspace, a catalogued name, its labels) and one row per series per minute (the agent's
-- aggregate). `labels_key` is the labels in a canonical order, so a series is found by equality.
-- `samples_1h` holds the hourly rollups (`observe.rollup`); retention prunes both.
CREATE TABLE IF NOT EXISTS p_observe.series (
    id           BIGSERIAL   PRIMARY KEY,
    workspace_id TEXT        NOT NULL,
    name         TEXT        NOT NULL,
    labels       JSONB       NOT NULL,
    labels_key   TEXT        NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_seen_at TIMESTAMPTZ NOT NULL,
    UNIQUE (workspace_id, name, labels_key)
);

CREATE TABLE IF NOT EXISTS p_observe.samples_1m (
    series_id BIGINT           NOT NULL REFERENCES p_observe.series (id) ON DELETE CASCADE,
    minute    TIMESTAMPTZ      NOT NULL,
    avg       DOUBLE PRECISION NOT NULL,
    min       DOUBLE PRECISION NOT NULL,
    max       DOUBLE PRECISION NOT NULL,
    last      DOUBLE PRECISION NOT NULL,
    count     SMALLINT         NOT NULL,
    PRIMARY KEY (series_id, minute)
);

CREATE INDEX IF NOT EXISTS series_workspace_name ON p_observe.series (workspace_id, name);

-- One aggregate per series per hour, summed from its minutes by `observe.rollup`.
CREATE TABLE IF NOT EXISTS p_observe.samples_1h (
    series_id BIGINT           NOT NULL REFERENCES p_observe.series (id) ON DELETE CASCADE,
    hour      TIMESTAMPTZ      NOT NULL,
    avg       DOUBLE PRECISION NOT NULL,
    min       DOUBLE PRECISION NOT NULL,
    max       DOUBLE PRECISION NOT NULL,
    last      DOUBLE PRECISION NOT NULL,
    count     SMALLINT         NOT NULL,
    PRIMARY KEY (series_id, hour)
);

CREATE INDEX IF NOT EXISTS samples_1m_minute ON p_observe.samples_1m (minute);
CREATE INDEX IF NOT EXISTS samples_1h_hour ON p_observe.samples_1h (hour);
