-- Second factors (spec 044 decision 26a): TOTP authenticators; passkeys extend these tables.
CREATE TABLE IF NOT EXISTS p_account.factors (
    id            TEXT        PRIMARY KEY,
    account_id    TEXT        NOT NULL,
    kind          TEXT        NOT NULL CHECK (kind IN ('totp')),
    name          TEXT        NOT NULL,
    -- RFC 6238 secret, sealed under `account:totp:{account_id}:{id}` (ONE_SEAL_KEYS).
    secret_sealed TEXT,
    -- NULL until a first code proves the authenticator holds the secret.
    confirmed_at  TIMESTAMPTZ,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at  TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS factors_account ON p_account.factors (account_id);

-- Ten single-use recovery codes per account, kept only as SHA-256 of `account:code`.
CREATE TABLE IF NOT EXISTS p_account.recovery_codes (
    account_id TEXT        NOT NULL,
    code_hash  TEXT        NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    used_at    TIMESTAMPTZ,
    PRIMARY KEY (account_id, code_hash)
);

-- Time steps already used per factor: a code works once.
CREATE TABLE IF NOT EXISTS p_account.used_steps (
    factor_id TEXT   NOT NULL REFERENCES p_account.factors (id) ON DELETE CASCADE,
    step      BIGINT NOT NULL,
    PRIMARY KEY (factor_id, step)
);

-- Wrong codes in a row: the sixth locks checking for fifteen minutes.
CREATE TABLE IF NOT EXISTS p_account.attempts (
    account_id   TEXT        PRIMARY KEY,
    failures     INTEGER     NOT NULL DEFAULT 0,
    locked_until TIMESTAMPTZ
);
