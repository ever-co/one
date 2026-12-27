-- The automatic checks of production routes (spec 037 / H16 decision 30): an
-- automatic check is keyed `<resource>/<route>` (one per route and workspace), and a resource a
-- team opted out gets none.
ALTER TABLE p_observe.uptime_checks ADD COLUMN IF NOT EXISTS auto_key TEXT;

CREATE UNIQUE INDEX IF NOT EXISTS uptime_checks_auto_key
    ON p_observe.uptime_checks (workspace_id, auto_key) WHERE auto_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS p_observe.uptime_auto_off (
    workspace_id TEXT        NOT NULL,
    resource_id  TEXT        NOT NULL,
    created_by   TEXT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, resource_id)
);
