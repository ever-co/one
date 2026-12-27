-- Deferred work, enqueued in the SAME transaction as the change that requires it.

CREATE TABLE IF NOT EXISTS one_job (
    id           BIGSERIAL   PRIMARY KEY,
    kind         TEXT        NOT NULL,
    payload      JSONB       NOT NULL,
    -- The earliest the job may run. NULL means as soon as a worker is free.
    run_at       TIMESTAMPTZ,
    -- NULL until a worker claims it; a stale claim (dead worker) is re-claimable by age.
    claimed_at   TIMESTAMPTZ,
    completed_at TIMESTAMPTZ,
    -- Parked = stopped for a human to look at. Not completed: the work did not happen.
    parked_at    TIMESTAMPTZ,
    attempts     INT         NOT NULL DEFAULT 0,
    last_error   TEXT,
    -- At-most-once enqueue for jobs that must never run twice.
    dedupe_key   TEXT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS one_job_claimable
    ON one_job (run_at NULLS FIRST, id)
    WHERE claimed_at IS NULL AND completed_at IS NULL AND parked_at IS NULL;

CREATE UNIQUE INDEX IF NOT EXISTS one_job_dedupe ON one_job (dedupe_key) WHERE dedupe_key IS NOT NULL;
