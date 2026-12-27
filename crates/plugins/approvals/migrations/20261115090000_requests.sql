-- Spec 044 / H23 decision 20: requests to act on what an environment's rule protects (rollout
-- waves, bulk deletes, restores, environment and resource deletes), and people's decisions on them.
CREATE TABLE IF NOT EXISTS p_approvals.requests (
    id                  TEXT        PRIMARY KEY,
    workspace_id        TEXT        NOT NULL,
    environment_id      TEXT        NOT NULL,
    action              TEXT        NOT NULL,
    subject             TEXT        NOT NULL,
    plan_hash           TEXT,
    -- The account that asked; NULL: the platform.
    requested_by        TEXT,
    reason              TEXT,
    -- The durable program to wake when it is decided or expires.
    program_id          TEXT,
    -- The rule's answer when it was asked, kept so a later change of the rule does not move a
    -- request already waiting.
    required            INT         NOT NULL CHECK (required BETWEEN 1 AND 5),
    approvers           JSONB       NOT NULL DEFAULT '[]',
    recent_auth_minutes INT,
    wait_minutes        INT,
    state               TEXT        NOT NULL DEFAULT 'pending'
                        CHECK (state IN ('pending', 'approved', 'rejected', 'expired', 'void', 'used')),
    expires_at          TIMESTAMPTZ NOT NULL,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    decided_at          TIMESTAMPTZ,
    -- Approved: when it may be used (after `wait_minutes`).
    ready_at            TIMESTAMPTZ,
    -- When its program was woken for the outcome.
    signalled_at        TIMESTAMPTZ,
    used_at             TIMESTAMPTZ
);

-- One open request per subject and action: asking again reuses it, or voids it for another plan.
CREATE UNIQUE INDEX IF NOT EXISTS requests_open
    ON p_approvals.requests (workspace_id, subject, action)
    WHERE state IN ('pending', 'approved');
CREATE INDEX IF NOT EXISTS requests_by_state
    ON p_approvals.requests (workspace_id, state, created_at DESC);
CREATE INDEX IF NOT EXISTS requests_due
    ON p_approvals.requests (expires_at)
    WHERE state IN ('pending', 'approved');

CREATE TABLE IF NOT EXISTS p_approvals.decisions (
    request_id  TEXT        NOT NULL REFERENCES p_approvals.requests (id) ON DELETE CASCADE,
    approver    TEXT        NOT NULL,
    decision    TEXT        NOT NULL CHECK (decision IN ('approve', 'reject')),
    comment     TEXT,
    at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (request_id, approver)
);
