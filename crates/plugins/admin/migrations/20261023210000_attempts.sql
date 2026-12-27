-- Failed step-up codes per account: five misses lock step-up for fifteen minutes.
CREATE TABLE IF NOT EXISTS p_admin.attempts (
    account_id   TEXT        PRIMARY KEY,
    failures     INTEGER     NOT NULL DEFAULT 0,
    locked_until TIMESTAMPTZ
);
