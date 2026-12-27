-- Log records (Zero 050 LogEntry). `message` is stored only under R79's rules; console output
-- never arrives here. A rolling retention window bounds the table.
CREATE TABLE IF NOT EXISTS p_logs.records (
    id            TEXT        PRIMARY KEY,
    workspace_id  TEXT        NOT NULL,
    project_id    TEXT        NOT NULL,
    deployment_id TEXT,
    env           TEXT,
    level         TEXT        NOT NULL,
    level_rank    SMALLINT    NOT NULL,
    source        TEXT        NOT NULL,
    route         TEXT        NOT NULL DEFAULT '',
    request_id    TEXT        NOT NULL DEFAULT '',
    tier          TEXT        NOT NULL DEFAULT '',
    cache_hit     BOOLEAN     NOT NULL DEFAULT false,
    provenance    JSONB       NOT NULL DEFAULT '{}',
    attributes    JSONB,
    replay        JSONB,
    message       TEXT,
    ts            TIMESTAMPTZ NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS records_project_ts ON p_logs.records (project_id, ts DESC, id DESC);
CREATE INDEX IF NOT EXISTS records_workspace_ts ON p_logs.records (workspace_id, ts DESC, id DESC);
CREATE INDEX IF NOT EXISTS records_deployment ON p_logs.records (deployment_id) WHERE deployment_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS records_ts ON p_logs.records (ts);

-- Per-environment tokens a runtime ingests with (only the hash is kept).
CREATE TABLE IF NOT EXISTS p_logs.ingest_tokens (
    token_hash   TEXT        PRIMARY KEY,
    workspace_id TEXT        NOT NULL,
    project_id   TEXT        NOT NULL,
    env          TEXT        NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    revoked_at   TIMESTAMPTZ
);
