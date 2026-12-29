-- One holds approvals, rate limits and the outcome of an upload. Ownership,
-- the fencing token and time are always read from the customer account.
CREATE TABLE IF NOT EXISTS p_edge_cloud.plans (
    id              TEXT PRIMARY KEY,
    workspace_id    TEXT NOT NULL,
    target_id       TEXT NOT NULL,
    resource_id     TEXT NOT NULL,
    environment     TEXT NOT NULL,
    action          TEXT NOT NULL CHECK (action = 'deploy'),
    hash            TEXT NOT NULL UNIQUE,
    base            JSONB NOT NULL,
    body            JSONB NOT NULL,
    created_by      TEXT NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL,
    expires_at      TIMESTAMPTZ NOT NULL,
    approved_by     TEXT,
    approved_at     TIMESTAMPTZ,
    state           TEXT NOT NULL CHECK (state IN ('open','approved','used')),
    CHECK ((state = 'open' AND approved_by IS NULL AND approved_at IS NULL)
        OR (state <> 'open' AND approved_by IS NOT NULL AND approved_at IS NOT NULL))
);

-- A version upload has no upstream idempotency guarantee. Commit the intent
-- before sending and keep it even if the worker vanishes without an answer.
CREATE TABLE IF NOT EXISTS p_edge_cloud.uploads (
    hash            TEXT PRIMARY KEY REFERENCES p_edge_cloud.plans(hash),
    provider        TEXT NOT NULL,
    account_id      TEXT NOT NULL,
    script          TEXT NOT NULL,
    holder          TEXT NOT NULL,
    fence           BIGINT NOT NULL CHECK (fence > 0),
    program         TEXT NOT NULL,
    reserved_at     BIGINT NOT NULL,
    checked_at      BIGINT,
    version         TEXT,
    state           TEXT NOT NULL CHECK (state IN ('reserved','unknown','verified')),
    CHECK ((state = 'verified') = (version IS NOT NULL))
);
-- A different plan must not evade an outstanding operation. A future separate
-- activation or abandonment migration can add terminal states to this index.
CREATE UNIQUE INDEX IF NOT EXISTS uploads_one_unsettled
    ON p_edge_cloud.uploads(provider, account_id, script)
    WHERE state IN ('reserved','unknown','verified');

CREATE TABLE IF NOT EXISTS p_edge_cloud.blocked (
    provider        TEXT NOT NULL,
    account_id      TEXT NOT NULL,
    until_epoch     BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (provider,account_id)
);
CREATE TABLE IF NOT EXISTS p_edge_cloud.budget (
    provider        TEXT NOT NULL,
    account_id      TEXT NOT NULL,
    slot            BIGINT NOT NULL,
    started         BIGINT NOT NULL,
    lane            TEXT NOT NULL CHECK (lane IN ('deploy','other')),
    calls           INTEGER NOT NULL CHECK (calls > 0),
    PRIMARY KEY (provider,account_id,lane,slot)
);
