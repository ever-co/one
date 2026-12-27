-- Staff: accounts with staff scopes, each behind TOTP step-up (spec 006).
CREATE TABLE IF NOT EXISTS p_admin.staff (
    account_id         TEXT        PRIMARY KEY,
    scopes             TEXT[]      NOT NULL,
    -- RFC 6238 secret, sealed (ONE_SEAL_KEYS); confirmed once a first code verified.
    totp_secret_sealed TEXT,
    totp_confirmed     BOOLEAN     NOT NULL DEFAULT false,
    created_by         TEXT,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Elevated browser sessions (a TOTP code, 30 minutes).
CREATE TABLE IF NOT EXISTS p_admin.elevations (
    session_id TEXT        PRIMARY KEY,
    account_id TEXT        NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS elevations_account ON p_admin.elevations (account_id);

-- Steps already used per account: a code works once.
CREATE TABLE IF NOT EXISTS p_admin.used_codes (
    account_id TEXT   NOT NULL,
    step       BIGINT NOT NULL,
    PRIMARY KEY (account_id, step)
);
