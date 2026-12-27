-- spec 082 / H61: the calls to a webhook trigger's address. A hook counts the calls
-- whose proof held within the current minute (60 a minute). An address whose proofs fail ten times
-- within a minute is blocked for 15 minutes; it is kept as its SHA-256 only, never the address,
-- and forgotten an hour after it last failed.
ALTER TABLE p_flows.hooks ADD COLUMN IF NOT EXISTS calls INT NOT NULL DEFAULT 0;
ALTER TABLE p_flows.hooks ADD COLUMN IF NOT EXISTS calls_since TIMESTAMPTZ;

CREATE TABLE IF NOT EXISTS p_flows.hook_failures (
    addr_hash     TEXT        PRIMARY KEY,
    count         INT         NOT NULL,
    since         TIMESTAMPTZ NOT NULL,
    blocked_until TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS hook_failures_since ON p_flows.hook_failures (since);
