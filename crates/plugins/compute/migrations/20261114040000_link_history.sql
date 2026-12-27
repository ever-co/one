-- A server's link history (spec 025 / H04, the console's status history): every time a node's
-- link came up, went down or was refused, with the reason, newest kept (200 per server).
CREATE TABLE p_compute.server_link_events (
    id             BIGINT      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    server_id      TEXT        NOT NULL,
    event          TEXT        NOT NULL CHECK (event IN ('up', 'down', 'refused')),
    mode           TEXT,
    reason         TEXT        NOT NULL DEFAULT '',
    boot_id        TEXT,
    agent_version  TEXT,
    replica_id     TEXT,
    at             TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX server_link_events_by_server ON p_compute.server_link_events (server_id, id DESC);
