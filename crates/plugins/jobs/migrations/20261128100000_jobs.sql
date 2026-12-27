-- Spec 040 / H19 (plan section 1): the runtime view of a resource's jobs (filled from releases)
-- and every run, one-off or scheduled. A run row never holds a variable's value or its
-- input: the command as asked, where it ran, how it ended and the last lines of its output.

CREATE TABLE IF NOT EXISTS p_jobs.jobs (
    id                    TEXT PRIMARY KEY,
    workspace_id          TEXT NOT NULL,
    resource_id           TEXT NOT NULL,
    name                  TEXT NOT NULL,
    scope                 TEXT NOT NULL DEFAULT 'resource'
                          CHECK (scope IN ('resource', 'standalone', 'server-task', 'host-task')),
    server_id             TEXT,
    schedule              TEXT,
    timezone              TEXT,
    release_id            TEXT,
    suspended             BOOLEAN NOT NULL DEFAULT false,
    suspend_reason        TEXT,
    consecutive_failures  INT NOT NULL DEFAULT 0,
    failing_since         TIMESTAMPTZ,
    last_run_id           TEXT,
    next_occurrence       TIMESTAMPTZ,
    created_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at            TIMESTAMPTZ,
    UNIQUE (resource_id, name)
);

CREATE TABLE IF NOT EXISTS p_jobs.runs (
    id              TEXT PRIMARY KEY,
    job_id          TEXT REFERENCES p_jobs.jobs (id),
    workspace_id    TEXT NOT NULL,
    project_id      TEXT,
    environment_id  TEXT,
    resource_id     TEXT,
    kind            TEXT NOT NULL CHECK (kind IN ('user', 'system')),
    trigger         TEXT NOT NULL CHECK (trigger IN ('schedule', 'manual', 'api', 'deploy', 'system')),
    occurrence      TIMESTAMPTZ,
    attempt         INT NOT NULL DEFAULT 1,
    run_key         TEXT NOT NULL UNIQUE,
    request_key     TEXT,
    process         TEXT,
    command         JSONB NOT NULL DEFAULT '[]'::jsonb,
    status          TEXT NOT NULL CHECK (status IN ('pending', 'running', 'succeeded', 'failed',
                        'timed_out', 'canceled', 'replaced', 'skipped', 'missed', 'unknown')),
    exit_code       INT,
    reason          TEXT,
    error           TEXT,
    target_id       TEXT,
    node_or_pod     TEXT,
    release_id      TEXT,
    tail            TEXT CHECK (tail IS NULL OR octet_length(tail) <= 4096),
    deadline_s      INT NOT NULL,
    requested_by    TEXT,
    program_id      TEXT,
    started_at      TIMESTAMPTZ,
    ended_at        TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX IF NOT EXISTS runs_occurrence
    ON p_jobs.runs (job_id, occurrence, attempt) WHERE occurrence IS NOT NULL;
CREATE INDEX IF NOT EXISTS runs_job_time ON p_jobs.runs (job_id, created_at DESC);
CREATE INDEX IF NOT EXISTS runs_resource_time ON p_jobs.runs (workspace_id, resource_id, created_at DESC);
CREATE UNIQUE INDEX IF NOT EXISTS runs_request_key
    ON p_jobs.runs (workspace_id, resource_id, request_key) WHERE request_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS p_jobs.host_task_flags (
    server_id   TEXT PRIMARY KEY,
    enabled     BOOLEAN NOT NULL DEFAULT false,
    run_as      TEXT NOT NULL DEFAULT 'root',
    changed_by  TEXT NOT NULL,
    changed_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
