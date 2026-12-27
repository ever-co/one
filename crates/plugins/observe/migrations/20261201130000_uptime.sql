-- Uptime checks (spec 037 / H16 decisions 29-30): what each check reads, its
-- state (`unknown` until it first runs, `up`, `down`), how many runs in a row failed, its last
-- result, and when it next runs. A `heartbeat` check holds the hash of its token and the time of
-- its last beat. `vantages` lists where it runs (`one`, One's probe, or node targets).
-- `config` never holds a secret: an http check's headers are sealed in `secret_sealed`.
CREATE TABLE IF NOT EXISTS p_observe.uptime_checks (
    id                   TEXT PRIMARY KEY,
    workspace_id         TEXT        NOT NULL,
    project_id           TEXT,
    resource_id          TEXT,
    name                 TEXT        NOT NULL,
    kind                 TEXT        NOT NULL CHECK (kind IN ('http', 'tcp', 'tls', 'dns', 'heartbeat')),
    target               TEXT        NOT NULL,
    config               JSONB       NOT NULL DEFAULT '{}',
    secret_sealed        TEXT,
    interval_s           INT         NOT NULL DEFAULT 60,
    timeout_s            INT         NOT NULL DEFAULT 10,
    failure_threshold    INT         NOT NULL DEFAULT 2,
    vantages             JSONB       NOT NULL DEFAULT '["one"]',
    auto                 BOOLEAN     NOT NULL DEFAULT false,
    state                TEXT        NOT NULL DEFAULT 'unknown' CHECK (state IN ('unknown', 'up', 'down')),
    failures             INT         NOT NULL DEFAULT 0,
    last_run_at          TIMESTAMPTZ,
    last_result          JSONB,
    next_run_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    heartbeat_token_hash TEXT        UNIQUE,
    last_beat_at         TIMESTAMPTZ,
    enabled              BOOLEAN     NOT NULL DEFAULT true,
    created_by           TEXT,
    created_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, name)
);

-- The probe's claim: a workspace's due checks, oldest first.
CREATE INDEX IF NOT EXISTS uptime_checks_due
    ON p_observe.uptime_checks (workspace_id, next_run_at) WHERE enabled;

-- A check's down times: open while `ended_at` is null (one at a time per check).
CREATE TABLE IF NOT EXISTS p_observe.uptime_incidents (
    id           TEXT PRIMARY KEY,
    workspace_id TEXT        NOT NULL,
    check_id     TEXT        NOT NULL REFERENCES p_observe.uptime_checks (id) ON DELETE CASCADE,
    started_at   TIMESTAMPTZ NOT NULL,
    ended_at     TIMESTAMPTZ,
    cause        TEXT        NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS uptime_incidents_open
    ON p_observe.uptime_incidents (check_id) WHERE ended_at IS NULL;
CREATE INDEX IF NOT EXISTS uptime_incidents_check
    ON p_observe.uptime_incidents (check_id, started_at DESC);
