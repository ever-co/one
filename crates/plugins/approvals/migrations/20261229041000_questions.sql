-- Shared, versioned review (spec 090 / H69). Existing rows and callers keep
-- their environment action, policy, approvals and version 1.
ALTER TABLE p_approvals.requests
    ADD COLUMN IF NOT EXISTS kind TEXT NOT NULL DEFAULT 'environment.action',
    ADD COLUMN IF NOT EXISTS version INT NOT NULL DEFAULT 1 CHECK (version > 0),
    ADD COLUMN IF NOT EXISTS asker_kind TEXT,
    ADD COLUMN IF NOT EXISTS asker_id TEXT,
    ADD COLUMN IF NOT EXISTS asker_run TEXT,
    ADD COLUMN IF NOT EXISTS on_behalf_of TEXT,
    ADD COLUMN IF NOT EXISTS home TEXT,
    ADD COLUMN IF NOT EXISTS home_url TEXT,
    ADD COLUMN IF NOT EXISTS home_seq BIGINT,
    ADD COLUMN IF NOT EXISTS title TEXT,
    ADD COLUMN IF NOT EXISTS effect TEXT,
    ADD COLUMN IF NOT EXISTS payload_hash TEXT,
    ADD COLUMN IF NOT EXISTS bound_to TEXT,
    ADD COLUMN IF NOT EXISTS group_key TEXT,
    ADD COLUMN IF NOT EXISTS session_only BOOLEAN NOT NULL DEFAULT false,
    ADD COLUMN IF NOT EXISTS review_permission TEXT,
    ADD COLUMN IF NOT EXISTS changes_allowed BOOLEAN NOT NULL DEFAULT false,
    ADD COLUMN IF NOT EXISTS links JSONB NOT NULL DEFAULT '[]';

ALTER TABLE p_approvals.requests DROP CONSTRAINT IF EXISTS requests_state_check;
ALTER TABLE p_approvals.requests ADD CONSTRAINT requests_state_check
    CHECK (state IN ('pending', 'approved', 'rejected', 'expired', 'void', 'used', 'canceled', 'changes_requested'));
CREATE INDEX IF NOT EXISTS requests_by_asker ON p_approvals.requests (workspace_id, asker_id)
    WHERE state = 'pending';

ALTER TABLE p_approvals.decisions
    ADD COLUMN IF NOT EXISTS version INT NOT NULL DEFAULT 1 CHECK (version > 0),
    -- An older server must never be able to grant a new permission.
    ADD COLUMN IF NOT EXISTS browser_verified BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE p_approvals.decisions DROP CONSTRAINT IF EXISTS decisions_decision_check;
ALTER TABLE p_approvals.decisions ADD CONSTRAINT decisions_decision_check
    CHECK (decision IN ('approve', 'reject', 'changes'));
ALTER TABLE p_approvals.decisions DROP CONSTRAINT IF EXISTS decisions_pkey;
ALTER TABLE p_approvals.decisions ADD PRIMARY KEY (request_id, version, approver);

CREATE TABLE IF NOT EXISTS p_approvals.versions (
    request_id TEXT NOT NULL REFERENCES p_approvals.requests (id) ON DELETE CASCADE,
    version INT NOT NULL CHECK (version > 0),
    payload JSONB NOT NULL CHECK (pg_column_size(payload) <= 65536),
    payload_hash TEXT NOT NULL,
    facts JSONB NOT NULL DEFAULT '{}',
    claims JSONB NOT NULL DEFAULT '{}',
    edited_by TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (request_id, version)
);
