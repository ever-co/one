-- Hosting log lines (spec 037 / H16 decision 7): records that carry a `resourceId` (a hosted
-- workload's output, its engine's events, its edge requests). LIST-partitioned by retention class
-- (days): `logs.prune` deletes each class's expired lines in slices (day partitions
-- need DDL at run time, which the plugin's run-time role may not issue in the role modes).
-- `message` is stored only under R79's rules (decision 5). Zero records stay in
-- `p_logs.records`, unchanged.
CREATE TABLE IF NOT EXISTS p_logs.lines (
    id              TEXT        NOT NULL,
    retention_class SMALLINT    NOT NULL CHECK (retention_class IN (7, 14, 30, 90, 365)),
    ts              TIMESTAMPTZ NOT NULL,
    workspace_id    TEXT        NOT NULL,
    project_id      TEXT        NOT NULL,
    environment_id  TEXT,
    resource_id     TEXT,
    process_key     TEXT,
    release_id      TEXT,
    target_id       TEXT,
    node_id         TEXT,
    deployment_id   TEXT,
    stream          TEXT        CHECK (stream IN ('stdout', 'stderr')),
    level           TEXT        NOT NULL,
    level_rank      SMALLINT    NOT NULL,
    source          TEXT        NOT NULL,
    route           TEXT        NOT NULL DEFAULT '',
    request_id      TEXT        NOT NULL DEFAULT '',
    attributes      JSONB,
    message         TEXT,
    search          TSVECTOR GENERATED ALWAYS AS (to_tsvector('simple', coalesce(message, ''))) STORED,
    PRIMARY KEY (retention_class, ts, id)
) PARTITION BY LIST (retention_class);

DO $$
DECLARE
    class INT;
BEGIN
    FOREACH class IN ARRAY ARRAY[7, 14, 30, 90, 365] LOOP
        EXECUTE format(
            'CREATE TABLE IF NOT EXISTS p_logs.lines_c%s PARTITION OF p_logs.lines FOR VALUES IN (%s)',
            class, class);
    END LOOP;
END $$;

-- Created on every partition (decision 8): a resource's lines newest first, a workspace's
-- problems, and full text over the bodies that are kept. The primary key serves the prune.
CREATE INDEX IF NOT EXISTS lines_resource_ts
    ON p_logs.lines (workspace_id, resource_id, ts DESC, id DESC);
CREATE INDEX IF NOT EXISTS lines_problems_ts
    ON p_logs.lines (workspace_id, ts DESC) WHERE level_rank >= 30;
CREATE INDEX IF NOT EXISTS lines_search
    ON p_logs.lines USING GIN (search) WHERE message IS NOT NULL;

-- A workspace's log settings (decision 5): `retain_bodies` can only narrow the installation's;
-- `access_log` is the edge's default for its routes (decision 21).
CREATE TABLE IF NOT EXISTS p_logs.settings (
    workspace_id  TEXT        PRIMARY KEY,
    retain_bodies TEXT        NOT NULL DEFAULT 'inherit' CHECK (retain_bodies IN ('inherit', 'off')),
    access_log    TEXT        NOT NULL DEFAULT 'sampled' CHECK (access_log IN ('full', 'sampled', 'off')),
    updated_by    TEXT,
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
