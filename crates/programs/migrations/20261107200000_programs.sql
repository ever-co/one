-- Durable programs (spec 023, H02): named state machines whose state lives in Postgres. The row,
-- never a job, is the source of truth; `one_job` and `NOTIFY one_program_wake` only wake it.
--
-- Times are written by the engine from its injected clock, so the fake clock drives leases,
-- back-off and deadlines in tests; the defaults are for hand-written rows only.

CREATE TABLE IF NOT EXISTS one_program (
    id               TEXT        PRIMARY KEY,                -- prg_<ULID>
    kind             TEXT        NOT NULL,                   -- <plugin id>.<name>, the root definition
    owner_plugin     TEXT        NOT NULL,
    subject          TEXT,                                   -- what it acts on (res_…, srv_…)
    workspace_id     TEXT,                                   -- NULL: an installation program (staff only)
    -- Exclusivity (decision 7): set while the program holds its group's slot for the subject. A
    -- queued program keeps its group in `queued_group` until it is promoted.
    exclusive_group  TEXT,
    queued_group     TEXT,
    -- The frame running now: `kind`, or a callee's (decision 6a). `frames` holds the suspended
    -- callers, innermost last: [{kind, then, state}].
    active_kind      TEXT        NOT NULL,
    label            TEXT        NOT NULL,
    state            JSONB       NOT NULL,
    frames           JSONB       NOT NULL DEFAULT '[]',
    returned         JSONB,                                  -- a callee's outcome, for the caller's `then` step
    outcome          JSONB,
    status           TEXT        NOT NULL
        CHECK (status IN ('running', 'waiting', 'succeeded', 'failed', 'canceled')),
    wait_reason      TEXT
        CHECK (wait_reason IN ('poll', 'retry', 'children', 'human', 'window', 'queued')),
    -- Compensation under way (decision 10): the status the program ends with once it is done.
    ending           TEXT        CHECK (ending IN ('canceled', 'failed')),
    parent_id        TEXT        REFERENCES one_program (id) ON DELETE SET NULL,
    -- A child whose failure the parent reads itself instead of failing with it (decision 6).
    parent_handles_failure BOOLEAN NOT NULL DEFAULT false,
    attempts         INT         NOT NULL DEFAULT 0,         -- failed tries of the current step
    step_seq         BIGINT      NOT NULL DEFAULT 0,         -- committed steps: the idempotency counter
    signal_seq       BIGINT      NOT NULL DEFAULT 0,         -- bumped by every signal (decision 5)
    last_error       TEXT,
    lease_owner      TEXT,
    lease_until      TIMESTAMPTZ,
    next_run_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    label_started_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    waiting_since    TIMESTAMPTZ,
    wait_until       TIMESTAMPTZ,                            -- the wake a poll or a retry asked for
    wait_window      JSONB,                                  -- the maintenance window waited for (9a)
    window_end       TIMESTAMPTZ,                            -- end of the opening it resumes in
    deadline_at      TIMESTAMPTZ,
    hard_deadline_at TIMESTAMPTZ,
    overdue_sent     BOOLEAN     NOT NULL DEFAULT false,     -- the program-level soft deadline fired
    overdue_label    TEXT,                                   -- the label an open `program.overdue` names
    created_by       TEXT,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    ended_at         TIMESTAMPTZ
);

-- One active program per (subject, exclusive group).
CREATE UNIQUE INDEX IF NOT EXISTS one_program_exclusive ON one_program (subject, exclusive_group)
    WHERE status IN ('running', 'waiting') AND exclusive_group IS NOT NULL;
-- What the worker claims and the sweep scans.
CREATE INDEX IF NOT EXISTS one_program_due ON one_program (next_run_at)
    WHERE status IN ('running', 'waiting');
CREATE INDEX IF NOT EXISTS one_program_parent ON one_program (parent_id) WHERE parent_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS one_program_queued ON one_program (subject, queued_group, created_at)
    WHERE wait_reason = 'queued';
CREATE INDEX IF NOT EXISTS one_program_subject ON one_program (subject, created_at DESC);
CREATE INDEX IF NOT EXISTS one_program_workspace ON one_program (workspace_id, created_at DESC);
CREATE INDEX IF NOT EXISTS one_program_ended ON one_program (ended_at) WHERE ended_at IS NOT NULL;

-- Named counters on a program (decision 5). Anyone permitted increments; the program decrements
-- at a step boundary, and only what it saw when the step began.
CREATE TABLE IF NOT EXISTS one_program_semaphore (
    program_id TEXT        NOT NULL REFERENCES one_program (id) ON DELETE CASCADE,
    name       TEXT        NOT NULL,
    count      INT         NOT NULL DEFAULT 0 CHECK (count >= 0),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (program_id, name)
);

-- One row per committed step (the console timeline). Never the program's state.
CREATE TABLE IF NOT EXISTS one_program_event (
    id         BIGSERIAL   PRIMARY KEY,
    program_id TEXT        NOT NULL REFERENCES one_program (id) ON DELETE CASCADE,
    seq        BIGINT      NOT NULL,
    label      TEXT        NOT NULL,
    kind       TEXT        NOT NULL,       -- started | next | wait | retry | human | call | return | done | failed | canceled | overdue | recovered | queued | promoted
    status     TEXT        NOT NULL,
    attempt    INT         NOT NULL,
    message    TEXT,
    started_at TIMESTAMPTZ,
    at         TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS one_program_event_program ON one_program_event (program_id, id);
CREATE INDEX IF NOT EXISTS one_program_event_at ON one_program_event (at);
