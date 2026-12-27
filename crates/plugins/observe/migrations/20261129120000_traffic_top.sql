-- Traffic top lists (spec 037 / H16 decision 21): each host's most asked paths, most
-- frequent referrer hosts and countries, summed per hour from the minutes the nodes' edges count.
-- No client address is kept here. Rows go with the hours' retention (`observe.rollup`).
CREATE TABLE IF NOT EXISTS p_observe.traffic_top (
    workspace_id TEXT        NOT NULL,
    host         TEXT        NOT NULL,
    kind         TEXT        NOT NULL CHECK (kind IN ('path', 'referrer', 'country')),
    hour         TIMESTAMPTZ NOT NULL,
    key          TEXT        NOT NULL,
    count        BIGINT      NOT NULL,
    PRIMARY KEY (workspace_id, host, kind, hour, key)
);

CREATE INDEX IF NOT EXISTS traffic_top_hour ON p_observe.traffic_top (hour);
