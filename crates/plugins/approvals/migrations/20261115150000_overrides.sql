-- Spec 044 / H23 decision 21: an admin of the environment may override a pending approval or a
-- freeze with a typed reason, and a request may be canceled.
ALTER TABLE p_approvals.requests
    ADD COLUMN IF NOT EXISTS overridden_by   TEXT,
    ADD COLUMN IF NOT EXISTS override_reason TEXT,
    ADD COLUMN IF NOT EXISTS canceled_by     TEXT;

ALTER TABLE p_approvals.requests DROP CONSTRAINT IF EXISTS requests_state_check;
ALTER TABLE p_approvals.requests
    ADD CONSTRAINT requests_state_check
    CHECK (state IN ('pending', 'approved', 'rejected', 'expired', 'void', 'used', 'canceled'));

-- A freeze override: while `until` is ahead, the environment's freezes refuse nothing; its rule's
-- approvals are still asked for.
CREATE TABLE IF NOT EXISTS p_approvals.overrides (
    id             TEXT        PRIMARY KEY,
    workspace_id   TEXT        NOT NULL,
    environment_id TEXT        NOT NULL,
    reason         TEXT        NOT NULL,
    created_by     TEXT        NOT NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    until          TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS overrides_open
    ON p_approvals.overrides (workspace_id, environment_id, until);
