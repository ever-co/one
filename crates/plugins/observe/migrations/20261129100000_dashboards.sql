-- Custom dashboards (spec 037 / H16 decision 24): a workspace's, or one of its
-- projects', panels (at most 30, each a metrics query, a view and thresholds) and the variables
-- their matchers name. Built-in dashboards are generated from the series catalogue, not stored.
CREATE TABLE IF NOT EXISTS p_observe.dashboards (
    id           TEXT        PRIMARY KEY,
    workspace_id TEXT        NOT NULL,
    project_id   TEXT,
    name         TEXT        NOT NULL,
    vars         JSONB       NOT NULL DEFAULT '[]',
    panels       JSONB       NOT NULL,
    created_by   TEXT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX IF NOT EXISTS dashboards_name
    ON p_observe.dashboards (workspace_id, (coalesce(project_id, '')), name);
