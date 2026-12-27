-- The events timeline (spec 037 / H16 decision 31): what happened to a workspace's
-- resources and nodes, taken once from the outbox (`source_event_id`) by the `observe.events`
-- consumer, with its allow-listed `detail`. Not partitioned: the run time may not create the next
-- month's partition; rows older than 90 days are deleted with the rollups, in slices.
-- `actor` and `audit_id` stay empty until producers name who caused an event.
CREATE TABLE IF NOT EXISTS p_observe.events (
    id              TEXT        PRIMARY KEY,
    occurred_at     TIMESTAMPTZ NOT NULL,
    workspace_id    TEXT        NOT NULL,
    project_id      TEXT,
    environment_id  TEXT,
    resource_id     TEXT,
    node_id         TEXT,
    kind            TEXT        NOT NULL,
    severity        TEXT        NOT NULL CHECK (severity IN ('info', 'success', 'warning', 'critical')),
    title           TEXT        NOT NULL,
    detail          JSONB       NOT NULL DEFAULT '{}',
    actor           TEXT,
    source          TEXT        NOT NULL,
    audit_id        TEXT,
    source_event_id TEXT        NOT NULL UNIQUE
);

-- A workspace's timeline newest first, and one resource's.
CREATE INDEX IF NOT EXISTS events_workspace_at
    ON p_observe.events (workspace_id, occurred_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS events_resource_at
    ON p_observe.events (workspace_id, resource_id, occurred_at DESC, id DESC)
    WHERE resource_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS events_at ON p_observe.events (occurred_at);
